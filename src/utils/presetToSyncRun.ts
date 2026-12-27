// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// GAP-3 of the AeroSync connected-remote gap-closure filone.
//
// `buildRemoteSyncInput` translates a FreeFileSync-style `PresetPlan` (the
// Plan tab's per-bucket preview) into the `SyncRunFile[]` / `SyncRunDirs`
// shape the `remoteSyncRunner` executes. It is the bridge that lets the
// unified Plan tab run a real connected-remote sync — deletes and overwrites
// included — instead of dispatching copy legs only.

import type { CompareResultEntry } from './compareEndpoints';
import type { BucketAction, PresetPlan } from './syncPresets';
import type { SyncRunDirs, SyncRunFile } from './remoteSyncRunner';

export interface RemoteSyncInput {
    files: SyncRunFile[];
    dirs: SyncRunDirs;
}

/**
 * GAP-7: timestamp suffix for keep-both renames. `2026-05-22T14:30:12.123Z`
 * collapses to `20260522T143012` — the legacy `SyncPanel` convention.
 */
export const defaultRenameSuffix = (): string =>
    new Date().toISOString().replace(/[-:]/g, '').replace(/\.\d+Z$/, '');

const toIso = (ms: number | null | undefined): string | null =>
    typeof ms === 'number' && Number.isFinite(ms) ? new Date(ms).toISOString() : null;

interface SideMeta {
    size: number;
    mtime: string | null;
    isDir: boolean;
}

const leftMeta = (e: CompareResultEntry): SideMeta => ({
    size: e.leftSize ?? 0,
    mtime: toIso(e.leftMtimeMs),
    isDir: e.leftIsDir === true,
});

const rightMeta = (e: CompareResultEntry): SideMeta => ({
    size: e.rightSize ?? 0,
    mtime: toIso(e.rightMtimeMs),
    isDir: e.rightIsDir === true,
});

/**
 * What the compare saw where a file is about to be written or deleted. A side with no size
 * holds no file. A folder says nothing: a file never replaces one.
 */
const seenAt = (e: CompareResultEntry, side: 'left' | 'right'): Pick<SyncRunFile, 'seenDestination'> => {
    const [size, modifiedMs, isDir] = side === 'left'
        ? [e.leftSize, e.leftMtimeMs, e.leftIsDir]
        : [e.rightSize, e.rightMtimeMs, e.rightIsDir];
    if (isDir === true) return {};
    if (typeof size !== 'number') return { seenDestination: { size: null, modifiedMs: null } };
    return { seenDestination: { size, modifiedMs: typeof modifiedMs === 'number' && Number.isFinite(modifiedMs) ? Math.trunc(modifiedMs) : null } };
};

/**
 * The path the runner resolves against both roots. GAP-5: recursive
 * connected-remote compares carry a `/`-separated `relativePath`; the flat
 * classifier sets it equal to `name`, so the fallback keeps both cases sound.
 */
const relPath = (e: CompareResultEntry): string => e.relativePath ?? e.name;
const sidePath = (e: CompareResultEntry, side: 'left' | 'right'): string =>
    (side === 'left' ? e.leftRelativePath : e.rightRelativePath) ?? relPath(e);

const sourceSha256 = (
    entry: CompareResultEntry,
    sourceSide: 'left' | 'right',
): string | null => {
    const checksum = sourceSide === 'left' ? entry.leftChecksum : entry.rightChecksum;
    const alg = sourceSide === 'left' ? entry.leftChecksumAlg : entry.rightChecksumAlg;
    return checksum && alg?.toLowerCase() === 'sha256' ? checksum : null;
};

/** Two paths with the same answer are one file on a disk that ignores case, or the Unicode form of a name. */
const samePlace = (path: string): string => path.normalize('NFC').toLowerCase().normalize('NFC');

/**
 * Says what the compare saw on `side` where `e` is about to be written. With no file of that
 * name there it is the one spelled in another way (`Foo.txt` here, `foo.txt` on the server): on
 * Windows and on a Mac they are one place, and "no file" refused the download in every run. On a
 * disk that tells them apart nothing was there, and only the disk knows: `foundAs` lets the
 * native side ask it. `compared` is every row of the compare, not only those to copy.
 */
const destinationFinder = (compared: CompareResultEntry[]) => {
    const rows: Partial<Record<'left' | 'right', Map<string, CompareResultEntry | null>>> = {};
    const fileOn = (e: CompareResultEntry, side: 'left' | 'right'): boolean => side === 'left'
        ? typeof e.leftSize === 'number' && e.leftIsDir !== true
        : typeof e.rightSize === 'number' && e.rightIsDir !== true;
    return (e: CompareResultEntry, side: 'left' | 'right'): Pick<SyncRunFile, 'seenDestination'> => {
        const own = seenAt(e, side);
        if (own.seenDestination?.size !== null) return own;
        let there = rows[side];
        if (!there) {
            there = new Map();
            for (const row of compared) {
                if (!fileOn(row, side)) continue;
                const place = samePlace(sidePath(row, side));
                // Two files here: the disk tells them apart.
                there.set(place, there.has(place) ? null : row);
            }
            rows[side] = there;
        }
        const other = there.get(samePlace(sidePath(e, side)));
        const seen = other && seenAt(other, side).seenDestination;
        return seen ? { seenDestination: { ...seen, foundAs: sidePath(other, side) } } : own;
    };
};

/**
 * Translate a resolved `PresetPlan` into the runner's input.
 *
 * @param plan         The plan derived from the connected-remote compare.
 * @param leftIsLocal  true when the compare's left side is the local panel
 *                     (pairKind `local-remote`); false for `remote-local`.
 * @param renameSuffix Timestamp suffix used for keep-both renames; injected
 *                     so tests stay deterministic.
 */
export const buildRemoteSyncInput = (
    plan: PresetPlan,
    leftIsLocal: boolean,
    renameSuffix: string = defaultRenameSuffix(),
): RemoteSyncInput => {
    const files: SyncRunFile[] = [];
    const dirs: SyncRunDirs = { remote: [], local: [] };

    // Right is remote iff left is local; left is remote otherwise.
    const rightIsRemote = leftIsLocal;
    const leftIsRemote = !leftIsLocal;
    const seenWhereWritten = destinationFinder(plan.bucketPlans.flatMap(bucket => bucket.entries));

    /**
     * The server's copy goes over a local file only because it is the newer
     * one: a cut upload looks like that, so the native side keeps the file when
     * the copy is only its beginning. Not when the user chose the direction
     * from the server, nor when the index says that only that side changed.
     */
    const serverNewer = (entry: CompareResultEntry, sourceSide: 'left' | 'right'): boolean => {
        if (entry.bucket === `newer-${sourceSide}`) return plan.preset === 'bisync' && !entry.previouslySynced;
        if (entry.bucket !== 'conflict' || plan.appliedOptions.conflictPolicy !== 'newer-wins') return false;
        return plan.preset === 'bisync' || plan.direction !== (sourceSide === 'left' ? 'left-to-right' : 'right-to-left');
    };

    const pushCopy = (
        entry: CompareResultEntry,
        sourceSide: 'left' | 'right',
        destIsRemote: boolean,
        overwrites: boolean,
    ): void => {
        if (entry.nameMatchBlocked) return;
        const meta = sourceSide === 'left' ? leftMeta(entry) : rightMeta(entry);
        const destSide = sourceSide === 'left' ? 'right' : 'left';
        if (meta.isDir) {
            // A directory entry is created (recursively, via the runner's
            // parent-dir pre-pass) on the destination; nested files surface
            // as their own rows in a recursive compare.
            (destIsRemote ? dirs.remote : dirs.local).push(sidePath(entry, sourceSide === 'left' ? 'right' : 'left'));
            return;
        }
        const { seenDestination } = seenWhereWritten(entry, destSide);
        files.push({
            ...(entry.baselineKey != null ? { baselineKey: entry.baselineKey } : {}),
            ...(entry.recoveryFenceTokens?.length ? { recoveryFenceTokens: [...entry.recoveryFenceTokens] } : {}),
            relativePath: sidePath(entry, sourceSide === 'left' ? 'right' : 'left'),
            ...(sidePath(entry, sourceSide) !== sidePath(entry, sourceSide === 'left' ? 'right' : 'left')
                ? { sourcePath: sidePath(entry, sourceSide) } : {}),
            action: destIsRemote ? 'upload' : 'download',
            size: meta.size,
            mtime: meta.mtime,
            overwritesExisting: overwrites,
            ...(seenDestination ? {
                seenDestination: !destIsRemote && serverNewer(entry, sourceSide)
                    ? { ...seenDestination, serverNewer: true } : seenDestination,
            } : {}),
            isDir: false,
            expectedSha256: destIsRemote ? null : sourceSha256(entry, sourceSide),
        });
    };

    const pushDelete = (
        entry: CompareResultEntry,
        targetSide: 'left' | 'right',
        targetIsRemote: boolean,
    ): void => {
        if (entry.nameMatchBlocked) return;
        const meta = targetSide === 'left' ? leftMeta(entry) : rightMeta(entry);
        // Never attach observed alias recoveryFenceTokens to delete operations:
        // deleting one spelling does not settle an interrupted alias transfer
        // or retire another spelling's recovery fence (7Abf1h).
        files.push({
            ...(entry.baselineKey != null ? { baselineKey: entry.baselineKey } : {}),
            relativePath: sidePath(entry, targetSide),
            action: targetIsRemote ? 'delete-remote' : 'delete-local',
            size: meta.size,
            mtime: null,
            ...seenAt(entry, targetSide),
            isDir: meta.isDir,
        });
    };

    // GAP-7: keep-both rename. Copy the source-side file to the destination
    // under a timestamped suffix (`file.txt.20260522T143012.bak`) so neither
    // diverging copy is lost. `sourcePath` carries the original path; the
    // runner reads the source and writes the suffixed destination.
    const pushRename = (
        entry: CompareResultEntry,
        sourceSide: 'left' | 'right',
        destIsRemote: boolean,
    ): void => {
        if (entry.nameMatchBlocked) return;
        const meta = sourceSide === 'left' ? leftMeta(entry) : rightMeta(entry);
        if (meta.isDir) return; // keep-both applies to files only
        const src = sidePath(entry, sourceSide);
        const dest = sidePath(entry, sourceSide === 'left' ? 'right' : 'left');
        files.push({
            relativePath: `${dest}.${renameSuffix}.bak`,
            sourcePath: src,
            action: destIsRemote ? 'upload' : 'download',
            size: meta.size,
            mtime: meta.mtime,
            overwritesExisting: false,
            seenDestination: { size: null, modifiedMs: null },
            isDir: false,
            expectedSha256: destIsRemote ? null : sourceSha256(entry, sourceSide),
        });
    };

    const isDelete = (f: SyncRunFile): boolean =>
        f.action === 'delete-remote' || f.action === 'delete-local';

    for (const bucket of plan.bucketPlans) {
        bucket.entries.forEach((entry, idx) => {
            const action: BucketAction = bucket.entryActions[idx] ?? bucket.action;
            switch (action) {
                case 'skip':
                case 'conflict-skip':
                    return;
                case 'rename-to-right':
                    pushRename(entry, 'left', rightIsRemote);
                    return;
                case 'rename-to-left':
                    pushRename(entry, 'right', leftIsRemote);
                    return;
                case 'copy-to-right':
                    pushCopy(entry, 'left', rightIsRemote, false);
                    return;
                case 'overwrite-right':
                    pushCopy(entry, 'left', rightIsRemote, true);
                    return;
                case 'copy-to-left':
                    pushCopy(entry, 'right', leftIsRemote, false);
                    return;
                case 'overwrite-left':
                    pushCopy(entry, 'right', leftIsRemote, true);
                    return;
                case 'delete-right':
                    pushDelete(entry, 'right', rightIsRemote);
                    return;
                case 'delete-left':
                    pushDelete(entry, 'left', leftIsRemote);
                    return;
                default:
                    return;
            }
        });
    }

    // GAP-10: deletes must run deepest-first. A recursive compare flags a
    // pruned directory and every descendant inside it, and the runner removes
    // a directory only once it is empty (`sync_remove_empty_dir`), and not at
    // all when a row under it did not complete. Sorting the delete entries by
    // descending path depth, after the copies, puts every row under a
    // directory before the directory row, so its children are gone (or known
    // to have stayed) when it is reached. The sort is stable, so entries at
    // the same depth keep their bucket order.
    const depthOf = (p: string): number => p.split('/').filter(Boolean).length;
    const copies = files.filter((f) => !isDelete(f));
    const deletes = files
        .filter(isDelete)
        .sort((a, b) => depthOf(b.relativePath) - depthOf(a.relativePath));

    return { files: [...copies, ...deletes], dirs };
};

/**
 * GAP-5 — translate a Compare-tab mirror selection into the runner's input.
 *
 * The Compare tab's "Mirror left to right" / "Mirror right to left" buttons
 * hand over a flat list of `only-*` + `newer-*` entries. This builds a
 * copy-only `RemoteSyncInput` (no deletes) so a connected-remote mirror runs
 * through the same recursive-capable `runRemoteSync` engine as the Plan tab,
 * instead of the flat top-level transfer planner.
 *
 * @param entries     The `only-<side>` + `newer-<side>` rows to copy.
 * @param sourceSide  Which compare side is the copy source.
 * @param leftIsLocal true for the `local-remote` pair kind.
 * @param compared    Every row of the compare. A copied row and the file spelled in another
 *                    way at its destination are two rows, and the other one is not in `entries`.
 */
export const buildMirrorSyncInput = (
    entries: CompareResultEntry[],
    sourceSide: 'left' | 'right',
    leftIsLocal: boolean,
    compared: CompareResultEntry[] = entries,
): RemoteSyncInput => {
    const files: SyncRunFile[] = [];
    const dirs: SyncRunDirs = { remote: [], local: [] };

    // Right is remote iff left is local. The destination is the side
    // opposite the source.
    const destIsRemote = sourceSide === 'left' ? leftIsLocal : !leftIsLocal;
    const destSide = sourceSide === 'left' ? 'right' : 'left';
    const seenWhereWritten = destinationFinder(compared);

    for (const entry of entries) {
        if (entry.nameMatchBlocked) continue;
        const meta = sourceSide === 'left' ? leftMeta(entry) : rightMeta(entry);
        const path = sidePath(entry, destSide);
        if (meta.isDir) {
            (destIsRemote ? dirs.remote : dirs.local).push(path);
            continue;
        }
        files.push({
            relativePath: path,
            ...(entry.baselineKey != null ? { baselineKey: entry.baselineKey } : {}),
            ...(entry.recoveryFenceTokens?.length ? { recoveryFenceTokens: [...entry.recoveryFenceTokens] } : {}),
            ...(sidePath(entry, sourceSide) !== path ? { sourcePath: sidePath(entry, sourceSide) } : {}),
            action: destIsRemote ? 'upload' : 'download',
            size: meta.size,
            mtime: meta.mtime,
            // `newer-*` rows overwrite an existing destination copy.
            overwritesExisting: entry.bucket === 'newer-left' || entry.bucket === 'newer-right',
            ...seenWhereWritten(entry, destSide),
            isDir: false,
        });
    }

    return { files, dirs };
};
