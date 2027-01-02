// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { canonicalNameMatcher } from './canonicalNames';
// Z.3.7 — Pure compare classifier for the dual-panel Compare view.
//
// Takes two flat directory listings (left + right) and bucketizes each
// distinct name into the six classic FreeFileSync-style outcomes:
//
//   only-left   — present in left, absent in right
//   only-right  — present in right, absent in left
//   newer-left  — present in both, left mtime newer than right
//   newer-right — present in both, right mtime newer than left
//   same        — present in both, considered equal per the active policy
//   conflict    — present in both but ambiguous (e.g. mtime within
//                 tolerance but sizes diverge, or one side is a directory
//                 and the other is a file)
//
// The classifier is intentionally synchronous, side-effect free and
// framework-agnostic so unit tests can pin every transition without
// mocking IPC. Directory recursion is out of scope for this slice (Z.3.7
// closure note covers the follow-up Z.3.7.2).

export type ComparePolicy =
    /** Two entries are "same" iff their sizes match (mtime ignored). */
    | 'size-only'
    /** Two entries are "same" iff sizes match AND mtime is within tolerance. */
    | 'size-and-mtime'
    /** Two entries are "same" iff mtime is within tolerance (size ignored). */
    | 'mtime-only';

export type CompareBucket =
    | 'only-left'
    | 'only-right'
    | 'newer-left'
    | 'newer-right'
    | 'same'
    | 'conflict';

export interface CompareInputEntry {
    name: string;
    isDir: boolean;
    size?: number | null;
    mtimeMs?: number | null;
}

export interface CompareResultEntry {
    baselineKey?: string;
    /** The sync index holds both sides from an earlier sync, so a newer side is the only one that changed since. */
    previouslySynced?: boolean;
    recoveryFenceTokens?: string[];
    leftRelativePath?: string;
    rightRelativePath?: string;
    nameMatchBlocked?: boolean;
    name: string;
    /**
     * Path of the entry relative to the compare root. For the flat
     * `compareEntries()` classifier this equals `name`; for a recursive
     * connected-remote scan (GAP-5, `recursiveCompare.ts`) it carries the
     * `/`-separated subdirectory path so the planner can recurse.
     */
    relativePath?: string;
    bucket: CompareBucket;
    leftIsDir?: boolean;
    rightIsDir?: boolean;
    leftSize?: number | null;
    rightSize?: number | null;
    leftMtimeMs?: number | null;
    rightMtimeMs?: number | null;
    leftChecksum?: string | null;
    leftChecksumAlg?: string | null;
    rightChecksum?: string | null;
    rightChecksumAlg?: string | null;
}

export interface CompareOptions {
    /** Defaults to `'size-and-mtime'` (FreeFileSync default). */
    policy?: ComparePolicy;
    /** Allowed clock skew when comparing mtimes; defaults to 2000 ms. */
    mtimeToleranceMs?: number;
    /** When true, treat directory↔directory pairs as `same` regardless of size/mtime. */
    skipDirectoryComparison?: boolean;
}

export interface CompareBucketStats {
    count: number;
    bytes: number;
}

export interface CompareResult {
    entries: CompareResultEntry[];
    buckets: Record<CompareBucket, CompareResultEntry[]>;
    stats: Record<CompareBucket, CompareBucketStats>;
    totals: { count: number; bytes: number };
    /** Paths the scan left out on both sides (links, unreadable ones): no
     *  bucket holds them, and with one here the sides are not known to match. */
    leftOut?: string[];
    /** Folders of versions AeroCloud saved, on either side: no sync copies
     *  them. Unlike `leftOut` the comparison is complete without them. */
    savedVersions?: string[];
    /** Echo of the options actually applied (after defaults). */
    appliedOptions: Required<CompareOptions>;
}

const BUCKETS: CompareBucket[] = [
    'only-left',
    'only-right',
    'newer-left',
    'newer-right',
    'same',
    'conflict',
];

const sizeFor = (entry: CompareInputEntry | undefined): number => {
    if (!entry || entry.isDir) return 0;
    if (typeof entry.size !== 'number' || !Number.isFinite(entry.size)) return 0;
    return Math.max(0, entry.size);
};

const mtimeFor = (entry: CompareInputEntry | undefined): number | null => {
    if (!entry) return null;
    if (typeof entry.mtimeMs !== 'number' || !Number.isFinite(entry.mtimeMs)) return null;
    return entry.mtimeMs;
};

const emptyStats = (): CompareBucketStats => ({ count: 0, bytes: 0 });

const indexByName = (entries: CompareInputEntry[]): Map<string, CompareInputEntry> => {
    const map = new Map<string, CompareInputEntry>();
    for (const entry of entries) {
        if (!entry || typeof entry.name !== 'string' || entry.name === '') continue;
        // First-wins: defensive against duplicate listings from providers
        // that surface the same name twice (e.g. case-folding on macOS
        // returned by some FTP servers).
        if (!map.has(entry.name)) map.set(entry.name, entry);
    }
    return map;
};

/**
 * Classify two sibling file listings into Compare buckets.
 *
 * The function never throws: malformed entries (missing name, NaN size,
 * etc.) are skipped silently so a partial provider response can still be
 * compared. Returns deterministic, sorted bucket arrays.
 */
export const compareEntries = (
    left: CompareInputEntry[],
    right: CompareInputEntry[],
    options: CompareOptions = {},
): CompareResult => {
    const policy: ComparePolicy = options.policy ?? 'size-and-mtime';
    const mtimeToleranceMs = Math.max(0, options.mtimeToleranceMs ?? 2000);
    const skipDirectoryComparison = options.skipDirectoryComparison ?? true;

    const leftMap = indexByName(left);
    const rightMap = indexByName(right);
    const pairs: { name: string; leftName?: string; rightName?: string; blocked?: boolean }[] = [];
    const used = new Set<string>();
    const matchName = canonicalNameMatcher([...leftMap.values()], [...rightMap.values()]);
    const leftKeys = new Set([...leftMap.keys()].map(name => name.normalize('NFC')));
    for (const name of leftMap.keys()) {
        try {
            const match = matchName(name);
            if (match) used.add(match.name);
            pairs.push({ name, leftName: name, rightName: match?.name });
        } catch {
            pairs.push({ name, leftName: name, blocked: true });
        }
    }
    for (const name of rightMap.keys()) {
        if (used.has(name)) continue;
        const blocked = leftKeys.has(name.normalize('NFC'));
        pairs.push({ name, rightName: name, blocked });
    }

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

    const push = (bucket: CompareBucket, row: CompareResultEntry, bytes: number) => {
        buckets[bucket].push(row);
        stats[bucket].count += 1;
        stats[bucket].bytes += bytes;
    };

    for (const pair of pairs) {
        const { name } = pair;
        const left = pair.leftName ? leftMap.get(pair.leftName) : undefined;
        const right = pair.rightName ? rightMap.get(pair.rightName) : undefined;
        if (pair.blocked) {
            push('conflict', {
                name,
                relativePath: name,
                bucket: 'conflict',
                nameMatchBlocked: true,
                leftIsDir: left?.isDir,
                rightIsDir: right?.isDir,
                leftRelativePath: left?.name,
                rightRelativePath: right?.name,
                leftSize: left?.size ?? null,
                rightSize: right?.size ?? null,
                leftMtimeMs: left?.mtimeMs ?? null,
                rightMtimeMs: right?.mtimeMs ?? null,
            }, Math.max(sizeFor(left), sizeFor(right)));
            continue;
        }

        if (left && !right) {
            push(
                'only-left',
                {
                    name,
                    relativePath: name,
                    bucket: 'only-left',
                    leftIsDir: left.isDir,
                    leftSize: left.size ?? null,
                    leftMtimeMs: left.mtimeMs ?? null,
                },
                sizeFor(left),
            );
            continue;
        }
        if (!left && right) {
            push(
                'only-right',
                {
                    name,
                    relativePath: name,
                    bucket: 'only-right',
                    rightIsDir: right.isDir,
                    rightSize: right.size ?? null,
                    rightMtimeMs: right.mtimeMs ?? null,
                },
                sizeFor(right),
            );
            continue;
        }
        if (!left || !right) continue;

        const row: CompareResultEntry = {
            name,
            relativePath: name,
            bucket: 'same',
            leftRelativePath: left.name,
            rightRelativePath: right.name,
            leftIsDir: left.isDir,
            rightIsDir: right.isDir,
            leftSize: left.size ?? null,
            rightSize: right.size ?? null,
            leftMtimeMs: left.mtimeMs ?? null,
            rightMtimeMs: right.mtimeMs ?? null,
        };
        const meanBytes = Math.max(sizeFor(left), sizeFor(right));

        if (left.isDir !== right.isDir) {
            row.bucket = 'conflict';
            row.nameMatchBlocked = true;
            push('conflict', row, meanBytes);
            continue;
        }

        if (left.isDir && right.isDir) {
            if (skipDirectoryComparison) {
                push('same', row, 0);
                continue;
            }
            // Fallthrough: caller asked for a "deep" compare but we treat
            // dirs as same here too — recursion belongs to Z.3.7.2.
            push('same', row, 0);
            continue;
        }

        const leftMtime = mtimeFor(left);
        const rightMtime = mtimeFor(right);
        const sizesEqual = sizeFor(left) === sizeFor(right);

        if (policy === 'size-only') {
            if (sizesEqual) {
                row.bucket = 'same';
                push('same', row, meanBytes);
            } else {
                row.bucket = 'conflict';
                push('conflict', row, meanBytes);
            }
            continue;
        }

        if (leftMtime === null || rightMtime === null) {
            // Missing mtime on at least one side: degrade gracefully.
            if (sizesEqual) {
                row.bucket = 'same';
                push('same', row, meanBytes);
            } else {
                row.bucket = 'conflict';
                push('conflict', row, meanBytes);
            }
            continue;
        }

        const mtimeDelta = leftMtime - rightMtime;
        const mtimeWithinTol = Math.abs(mtimeDelta) <= mtimeToleranceMs;

        if (policy === 'mtime-only') {
            if (mtimeWithinTol) {
                row.bucket = 'same';
                push('same', row, meanBytes);
            } else if (mtimeDelta > 0) {
                row.bucket = 'newer-left';
                push('newer-left', row, sizeFor(left));
            } else {
                row.bucket = 'newer-right';
                push('newer-right', row, sizeFor(right));
            }
            continue;
        }

        // size-and-mtime (default)
        if (mtimeWithinTol && sizesEqual) {
            row.bucket = 'same';
            push('same', row, meanBytes);
        } else if (mtimeWithinTol && !sizesEqual) {
            row.bucket = 'conflict';
            push('conflict', row, meanBytes);
        } else if (mtimeDelta > 0) {
            row.bucket = 'newer-left';
            push('newer-left', row, sizeFor(left));
        } else {
            row.bucket = 'newer-right';
            push('newer-right', row, sizeFor(right));
        }
    }

    // Stable alphabetical order inside each bucket for predictable UI.
    for (const bucket of BUCKETS) {
        buckets[bucket].sort((a, b) => a.name.localeCompare(b.name));
    }

    const entries: CompareResultEntry[] = BUCKETS.flatMap((bucket) => buckets[bucket]);

    const totals = BUCKETS.reduce(
        (acc, bucket) => ({
            count: acc.count + stats[bucket].count,
            bytes: acc.bytes + stats[bucket].bytes,
        }),
        { count: 0, bytes: 0 },
    );

    return {
        entries,
        buckets,
        stats,
        totals,
        appliedOptions: { policy, mtimeToleranceMs, skipDirectoryComparison },
    };
};

/**
 * The result without the rows at the given positions of `entries`. The scan
 * sends no row for an identical file, so `same` and the identical share of the
 * totals stay as the scan counted them.
 */
export const withoutEntries = (result: CompareResult, leftOut: readonly boolean[]): CompareResult => {
    const removed = new Set(result.entries.filter((_, index) => leftOut[index]));
    if (removed.size === 0) return result;
    const buckets = { ...result.buckets };
    const stats = { ...result.stats };
    let { count, bytes } = result.totals;
    for (const bucket of BUCKETS) {
        buckets[bucket] = result.buckets[bucket].filter((entry) => !removed.has(entry));
        const gone = result.buckets[bucket].filter((entry) => removed.has(entry));
        const goneBytes = gone.reduce(
            (sum, entry) => sum + Math.max(entry.leftIsDir ? 0 : entry.leftSize ?? 0, entry.rightIsDir ? 0 : entry.rightSize ?? 0),
            0,
        );
        stats[bucket] = {
            count: Math.max(0, stats[bucket].count - gone.length),
            bytes: Math.max(0, stats[bucket].bytes - goneBytes),
        };
        count -= gone.length;
        bytes -= goneBytes;
    }
    return {
        ...result,
        entries: BUCKETS.flatMap((bucket) => buckets[bucket]),
        buckets,
        stats,
        totals: { count: Math.max(0, count), bytes: Math.max(0, bytes) },
    };
};

/**
 * Convenience selector: pick the names of every entry that falls in the
 * "interesting" buckets for a mirror-left→right transfer (i.e. things the
 * right panel does NOT have yet, or that left holds a newer copy of).
 */
export const namesToMirrorLeftToRight = (result: CompareResult): string[] => [
    ...result.buckets['only-left'].map((entry) => entry.name),
    ...result.buckets['newer-left'].map((entry) => entry.name),
];

export const namesToMirrorRightToLeft = (result: CompareResult): string[] => [
    ...result.buckets['only-right'].map((entry) => entry.name),
    ...result.buckets['newer-right'].map((entry) => entry.name),
];

/**
 * How many entries a bucket counts but does not carry as rows.
 *
 * `stats` and `buckets` answer two different questions: the stats count what
 * the scan classified, the buckets hold the rows it can list. The recursive
 * backend path reports identical files as a total instead of sending one row
 * each, so `stats.same.count` can exceed `buckets.same.length` while every
 * other bucket keeps the two equal. Any surface that prints a per-bucket count
 * has to take it from the stats and say how many entries it is not listing:
 * reading a count off rows that were never sent is what made the compare panel
 * report every scan as fully out of sync.
 */
export const unlistedEntryCount = (counted: number, listed: number): number => {
    if (!Number.isFinite(counted) || !Number.isFinite(listed)) return 0;
    return Math.max(0, Math.floor(counted) - Math.max(0, Math.floor(listed)));
};

export const __TEST_ONLY__ = {
    BUCKETS,
};
