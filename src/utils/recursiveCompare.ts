// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// GAP-5 of the AeroSync residual-gap closure filone.
//
// `adaptFileComparisons` bridges the recursive backend tree scan
// (`compare_directories` / `provider_compare_directories` /
// `compare_local_directories`, which return a `CompareReport` whose
// `differences` carry `/`-separated `relative_path` values) into the flat
// `CompareResult` shape the unified Compare/Plan tabs already consume.
//
// The unified Compare tab used to run the pure, flat `compareEntries()` over
// the already-loaded top-level listings, so a connected-remote preset against
// a remote with subdirectories only ever acted on the top level. This adapter
// lets the same Compare/Plan/runner pipeline operate on a full recursive tree:
// every `CompareResultEntry` it produces carries `relativePath`, and
// `presetToSyncRun` + `remoteSyncRunner` already honour nested paths.

import type { CompareSummary, FileComparison, FileInfo, ModifyWindow, SyncStatus } from '../types';
import type {
    CompareBucket,
    CompareBucketStats,
    CompareResult,
    CompareResultEntry,
} from './compareEndpoints';

const BUCKETS: CompareBucket[] = [
    'only-left',
    'only-right',
    'newer-left',
    'newer-right',
    'same',
    'conflict',
];

const emptyStats = (): CompareBucketStats => ({ count: 0, bytes: 0 });

const basename = (relativePath: string): string => {
    const parts = relativePath.split('/').filter(Boolean);
    return parts.length > 0 ? parts[parts.length - 1] : relativePath;
};

const parseMtime = (modified: string | null | undefined): number | null => {
    if (!modified) return null;
    const ms = Date.parse(modified);
    return Number.isFinite(ms) ? ms : null;
};

const sizeOf = (info: FileInfo | null | undefined): number => {
    if (!info || info.is_dir) return 0;
    return typeof info.size === 'number' && Number.isFinite(info.size)
        ? Math.max(0, info.size)
        : 0;
};

/**
 * Map a backend `SyncStatus` onto a Compare bucket. The mapping depends on
 * which visual side holds the local panel: `local_*` statuses become
 * `*-left` when the left panel is local, `*-right` otherwise.
 *
 * `size_mismatch` (same timestamp, diverging size) collapses to `conflict`,
 * matching the flat classifier's treatment of an ambiguous pair.
 */
const statusToBucket = (
    status: SyncStatus,
    leftIsLocal: boolean,
): CompareBucket | null => {
    switch (status) {
        case 'identical':
            return 'same';
        case 'conflict':
        case 'size_mismatch':
            return 'conflict';
        case 'local_only':
            return leftIsLocal ? 'only-left' : 'only-right';
        case 'remote_only':
            return leftIsLocal ? 'only-right' : 'only-left';
        case 'local_newer':
            return leftIsLocal ? 'newer-left' : 'newer-right';
        case 'remote_newer':
            return leftIsLocal ? 'newer-right' : 'newer-left';
        default: {
            // Exhaustive by construction: every `SyncStatus` above maps to a
            // bucket. This matters more than it looks, because the totals
            // rebuild the `same` bucket by subtracting the rows that landed
            // in a bucket from what the scan examined, so a status dropped
            // here would not vanish, it would be counted as an identical
            // file. Adding a variant to the union without mapping it fails
            // this assignment at build time instead.
            const unmapped: never = status;
            void unmapped;
            return null;
        }
    }
};

/**
 * Translate a recursive `FileComparison[]` into the flat `CompareResult`
 * structure consumed by `CompareTabContent`, `derivePresetPlan` and
 * `buildRemoteSyncInput`.
 *
 * @param comparisons  Raw difference rows from a compare command.
 * @param leftIsLocal  true for the `local-remote` pair kind (left panel is
 *                     local), false for `remote-local`.
 * @param summary      Optional backend `CompareSummary`: the rows omit
 *                     identical files, so without it the totals cover only the
 *                     differences and every non-empty compare reads as 100%
 *                     out of sync. With it, totals divide by what the scan
 *                     examined and the `same` bucket is reconstructed by
 *                     subtraction (no identical rows cross the wire).
 *
 * Directory rows are kept only when one side is missing entirely
 * (`only-left` / `only-right`) so empty directories still get created; a
 * directory present on both sides carries no meaningful size/mtime delta and
 * is dropped.
 */
export const adaptFileComparisons = (
    comparisons: FileComparison[] | null | undefined,
    leftIsLocal: boolean,
    summary?: CompareSummary | null,
    modifyWindow?: ModifyWindow | null,
    leftOut?: string[] | null,
    savedVersions?: string[] | null,
): CompareResult => {
    const buckets: Record<CompareBucket, CompareResultEntry[]> = {
        'only-left': [],
        'only-right': [],
        'newer-left': [],
        'newer-right': [],
        same: [],
        conflict: [],
    };
    const stats: Record<CompareBucket, CompareBucketStats> = {
        'only-left': emptyStats(),
        'only-right': emptyStats(),
        'newer-left': emptyStats(),
        'newer-right': emptyStats(),
        same: emptyStats(),
        conflict: emptyStats(),
    };

    for (const fc of comparisons ?? []) {
        if (!fc || typeof fc.relative_path !== 'string' || fc.relative_path === '') {
            continue;
        }
        const bucket = statusToBucket(fc.status, leftIsLocal);
        if (!bucket) continue;

        // Drop directory rows that are present on both sides: their size and
        // mtime are filesystem block metadata, not content, so any compare
        // verdict on them is noise. A file/directory mismatch is a real
        // difference and must not be counted as identical by the summary.
        if (!fc.name_match_blocked && fc.local_info?.is_dir && fc.remote_info?.is_dir) {
            continue;
        }

        const leftInfo = leftIsLocal ? fc.local_info : fc.remote_info;
        const rightInfo = leftIsLocal ? fc.remote_info : fc.local_info;

        const row: CompareResultEntry = {
            baselineKey: fc.baseline_key ?? undefined,
            ...(fc.previously_synced ? { previouslySynced: true } : {}),
            ...(fc.recovery_fence_tokens?.length ? { recoveryFenceTokens: [...fc.recovery_fence_tokens] } : {}),
            name: basename(fc.relative_path),
            relativePath: fc.relative_path,
            leftRelativePath: (leftIsLocal ? fc.local_relative_path : fc.remote_relative_path) ?? undefined,
            rightRelativePath: (leftIsLocal ? fc.remote_relative_path : fc.local_relative_path) ?? undefined,
            nameMatchBlocked: fc.name_match_blocked,
            bucket,
            leftIsDir: leftInfo?.is_dir ?? fc.is_dir,
            rightIsDir: rightInfo?.is_dir ?? fc.is_dir,
            leftSize: leftInfo ? leftInfo.size : null,
            rightSize: rightInfo ? rightInfo.size : null,
            leftMtimeMs: parseMtime(leftInfo?.modified),
            rightMtimeMs: parseMtime(rightInfo?.modified),
            leftChecksum: leftInfo?.checksum ?? null,
            leftChecksumAlg: leftInfo?.checksum_alg ?? null,
            rightChecksum: rightInfo?.checksum ?? null,
            rightChecksumAlg: rightInfo?.checksum_alg ?? null,
        };

        // Bytes at stake: the larger side, mirroring `compareEndpoints`.
        const bytes = Math.max(sizeOf(leftInfo), sizeOf(rightInfo));
        buckets[bucket].push(row);
        stats[bucket].count += 1;
        stats[bucket].bytes += bytes;
    }

    // Stable order inside each bucket by full relative path so nested files
    // group under their directory in the UI.
    for (const bucket of BUCKETS) {
        buckets[bucket].sort((a, b) =>
            (a.relativePath ?? a.name).localeCompare(b.relativePath ?? b.name),
        );
    }

    const entries: CompareResultEntry[] = BUCKETS.flatMap((bucket) => buckets[bucket]);
    let totals = BUCKETS.reduce(
        (acc, bucket) => ({
            count: acc.count + stats[bucket].count,
            bytes: acc.bytes + stats[bucket].bytes,
        }),
        { count: 0, bytes: 0 },
    );

    if (summary) {
        // The rows omit identical files, so the totals above cover only the
        // differences. Re-anchor them to what the scan examined and rebuild
        // the `same` bucket by subtraction: the backend never emits identical
        // file rows, and both-sides directory rows are dropped above, so the
        // row-derived `same` stats stay empty and the overwrite is exact.
        // Clamped at zero against any backend/adapter drift.
        //
        // By subtraction, deliberately, and not from `summary.identical_count`
        // even though the backend ships it: subtracting keeps the panel's
        // "Differences" number equal to the rows it actually lists, which is
        // the number a reader can check by eye. Taking the identical count
        // straight from the backend would count a dropped row as neither, and
        // the panel would claim a difference it does not show. The two agree
        // today, since a directory on both sides is always classified
        // identical, which is exactly what the drop above removes.
        const examinedCount = Math.max(0, Math.floor(summary.examined_count));
        const examinedBytes = Math.max(0, summary.examined_bytes);
        const rowCount = totals.count - stats.same.count;
        const rowBytes = totals.bytes - stats.same.bytes;
        stats.same.count = Math.max(0, examinedCount - rowCount);
        stats.same.bytes = Math.max(0, examinedBytes - rowBytes);
        totals = { count: examinedCount, bytes: examinedBytes };
    }

    return {
        entries,
        buckets,
        stats,
        totals,
        ...(leftOut?.length ? { leftOut } : {}),
        ...(savedVersions?.length ? { savedVersions } : {}),
        // Preserve the backend's effective rule for Plan and CLI export.
        // Missing/invalid runtime metadata cannot authorize timestamp writes.
        appliedOptions: {
            policy: modifyWindow?.kind === 'seconds'
                && Number.isSafeInteger(modifyWindow.secs) && modifyWindow.secs >= 0
                && Number.isSafeInteger(modifyWindow.secs * 1000) ? 'size-and-mtime' : 'size-only',
            mtimeToleranceMs: modifyWindow?.kind === 'seconds'
                && Number.isSafeInteger(modifyWindow.secs) && modifyWindow.secs >= 0
                && Number.isSafeInteger(modifyWindow.secs * 1000) ? modifyWindow.secs * 1000 : 0,
            skipDirectoryComparison: true,
        },
    };
};
