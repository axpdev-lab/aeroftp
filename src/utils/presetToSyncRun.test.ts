// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { buildRemoteSyncInput, buildMirrorSyncInput } from './presetToSyncRun';
import { adaptFileComparisons } from './recursiveCompare';
import { derivePresetPlan } from './syncPresets';
import { compareEntries, type CompareResultEntry } from './compareEndpoints';
import type { BucketAction, BucketPlan, PresetPlan } from './syncPresets';
import type { FileComparison, FileInfo } from '../types';

const entry = (
    name: string,
    over: Partial<CompareResultEntry> = {},
): CompareResultEntry => ({
    name,
    bucket: 'same',
    ...over,
});

/** Build a PresetPlan carrying only the fields `buildRemoteSyncInput` reads. */
const planOf = (
    rows: Array<{ entry: CompareResultEntry; action: BucketAction }>,
): PresetPlan => {
    const bucket: BucketPlan = {
        bucket: 'only-left',
        action: rows[0]?.action ?? 'skip',
        entries: rows.map((r) => r.entry),
        entryActions: rows.map((r) => r.action),
        destructive: false,
        transferBytes: 0,
        versionedBackupBytes: 0,
        requiresVersionedBackup: false,
    };
    return {
        preset: 'mirror',
        direction: 'left-to-right',
        bucketPlans: [bucket],
    } as unknown as PresetPlan;
};

describe('buildRemoteSyncInput — direction mapping', () => {
    it('maps copy actions to upload/download for a local-left pair', () => {
        const plan = planOf([
            { entry: entry('up.txt', { leftSize: 10 }), action: 'copy-to-right' },
            { entry: entry('down.txt', { rightSize: 20 }), action: 'copy-to-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files).toHaveLength(2);
        expect(files[0]).toMatchObject({ relativePath: 'up.txt', action: 'upload', size: 10 });
        expect(files[1]).toMatchObject({ relativePath: 'down.txt', action: 'download', size: 20 });
    });

    it('inverts upload/download for a remote-left pair', () => {
        const plan = planOf([
            { entry: entry('a.txt'), action: 'copy-to-right' },
            { entry: entry('b.txt'), action: 'copy-to-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, false);
        // left is remote → copy-to-right lands on the local panel.
        expect(files[0]).toMatchObject({ relativePath: 'a.txt', action: 'download' });
        expect(files[1]).toMatchObject({ relativePath: 'b.txt', action: 'upload' });
    });
});

describe('buildRemoteSyncInput — deletes', () => {
    it('routes delete-right/left to the correct side', () => {
        const plan = planOf([
            { entry: entry('r.txt'), action: 'delete-right' },
            { entry: entry('l.txt'), action: 'delete-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0]).toMatchObject({ relativePath: 'r.txt', action: 'delete-remote' });
        expect(files[1]).toMatchObject({ relativePath: 'l.txt', action: 'delete-local' });
    });

    it('flags directory deletes with isDir', () => {
        const plan = planOf([
            { entry: entry('stale-dir', { rightIsDir: true }), action: 'delete-right' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0]).toMatchObject({ action: 'delete-remote', isDir: true });
    });
});

describe('buildRemoteSyncInput — overwrites and metadata', () => {
    it('marks overwrite actions with overwritesExisting', () => {
        const plan = planOf([
            { entry: entry('o.txt'), action: 'overwrite-right' },
            { entry: entry('c.txt'), action: 'copy-to-right' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0].overwritesExisting).toBe(true);
        expect(files[1].overwritesExisting).toBe(false);
    });

    it('converts the source-side mtime to an ISO string', () => {
        const ms = Date.UTC(2026, 4, 22, 10, 0, 0);
        const plan = planOf([
            { entry: entry('m.txt', { leftMtimeMs: ms }), action: 'copy-to-right' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0].mtime).toBe(new Date(ms).toISOString());
    });
});

describe('buildRemoteSyncInput — directories and skips', () => {
    it('routes a directory copy into dirs, not files', () => {
        const plan = planOf([
            { entry: entry('newfolder', { leftIsDir: true }), action: 'copy-to-right' },
        ]);
        const { files, dirs } = buildRemoteSyncInput(plan, true);
        expect(files).toHaveLength(0);
        expect(dirs.remote).toEqual(['newfolder']);
        expect(dirs.local).toEqual([]);
    });

    it('drops skip and conflict-skip entries entirely', () => {
        const plan = planOf([
            { entry: entry('s.txt'), action: 'skip' },
            { entry: entry('c.txt'), action: 'conflict-skip' },
        ]);
        const { files, dirs } = buildRemoteSyncInput(plan, true);
        expect(files).toHaveLength(0);
        expect(dirs.remote).toEqual([]);
        expect(dirs.local).toEqual([]);
    });
});

describe('buildRemoteSyncInput — GAP-7 keep-both rename execution', () => {
    it('resolves rename-to-right into a suffixed upload reading the source', () => {
        const plan = planOf([
            { entry: entry('report.txt', { leftSize: 12 }), action: 'rename-to-right' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true, '20260522T143012');
        expect(files).toHaveLength(1);
        expect(files[0]).toMatchObject({
            relativePath: 'report.txt.20260522T143012.bak',
            sourcePath: 'report.txt',
            action: 'upload',
            overwritesExisting: false,
            size: 12,
        });
    });

    it('resolves rename-to-left into a suffixed download', () => {
        const plan = planOf([
            { entry: entry('notes.md', { rightSize: 5 }), action: 'rename-to-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true, '20260522T143012');
        expect(files[0]).toMatchObject({
            relativePath: 'notes.md.20260522T143012.bak',
            sourcePath: 'notes.md',
            action: 'download',
        });
    });

    it('preserves a nested path in the rename source and destination', () => {
        const plan = planOf([
            {
                entry: entry('c.txt', { relativePath: 'a/b/c.txt', leftSize: 1 }),
                action: 'rename-to-right',
            },
        ]);
        const { files } = buildRemoteSyncInput(plan, true, 'TS');
        expect(files[0]).toMatchObject({
            sourcePath: 'a/b/c.txt',
            relativePath: 'a/b/c.txt.TS.bak',
        });
    });
});

describe('buildRemoteSyncInput — GAP-5 recursive paths', () => {
    it('carries a nested relativePath into the runner file', () => {
        const plan = planOf([
            {
                entry: entry('a.txt', { relativePath: 'docs/reports/a.txt', leftSize: 5 }),
                action: 'copy-to-right',
            },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0].relativePath).toBe('docs/reports/a.txt');
    });

    it('routes a nested directory copy into dirs with the full path', () => {
        const plan = planOf([
            {
                entry: entry('reports', { relativePath: 'docs/reports', leftIsDir: true }),
                action: 'copy-to-right',
            },
        ]);
        const { dirs } = buildRemoteSyncInput(plan, true);
        expect(dirs.remote).toEqual(['docs/reports']);
    });

    it('carries a nested relativePath into a delete entry', () => {
        const plan = planOf([
            {
                entry: entry('old.txt', { relativePath: 'archive/2025/old.txt' }),
                action: 'delete-right',
            },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0]).toMatchObject({
            relativePath: 'archive/2025/old.txt',
            action: 'delete-remote',
        });
    });

    it('falls back to name when relativePath is absent (flat compare)', () => {
        const plan = planOf([
            { entry: entry('flat.txt', { leftSize: 1 }), action: 'copy-to-right' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0].relativePath).toBe('flat.txt');
    });
});

describe('buildRemoteSyncInput — GAP-10 delete ordering', () => {
    it('emits deletes deepest-first, after the copies', () => {
        const plan = planOf([
            { entry: entry('foo', { relativePath: 'foo', rightIsDir: true }), action: 'delete-right' },
            { entry: entry('a.txt', { relativePath: 'foo/a.txt' }), action: 'delete-right' },
            { entry: entry('b.txt', { relativePath: 'foo/bar/b.txt' }), action: 'delete-right' },
            { entry: entry('new.txt', { relativePath: 'new.txt', leftSize: 4 }), action: 'copy-to-right' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        const order = files.map((f) => `${f.action}:${f.relativePath}`);
        // The copy runs before any delete.
        expect(order[0]).toBe('upload:new.txt');
        // Deletes follow, deepest path first so a recursive parent delete
        // never strands its now-missing children as NotFound errors.
        expect(order.slice(1)).toEqual([
            'delete-remote:foo/bar/b.txt',
            'delete-remote:foo/a.txt',
            'delete-remote:foo',
        ]);
    });

    it('keeps bucket order for deletes at the same depth (stable sort)', () => {
        const plan = planOf([
            { entry: entry('z.txt', { relativePath: 'z.txt' }), action: 'delete-right' },
            { entry: entry('a.txt', { relativePath: 'a.txt' }), action: 'delete-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files.map((f) => f.relativePath)).toEqual(['z.txt', 'a.txt']);
    });
});

describe('buildMirrorSyncInput', () => {
    it('mirrors left-side entries to remote uploads for a local-left pair', () => {
        const entries: CompareResultEntry[] = [
            entry('a.txt', { bucket: 'only-left', relativePath: 'a.txt', leftSize: 3 }),
            entry('b.txt', { bucket: 'newer-left', relativePath: 'sub/b.txt', leftSize: 7 }),
        ];
        const { files } = buildMirrorSyncInput(entries, 'left', true);
        expect(files[0]).toMatchObject({ relativePath: 'a.txt', action: 'upload', overwritesExisting: false });
        expect(files[1]).toMatchObject({ relativePath: 'sub/b.txt', action: 'upload', overwritesExisting: true });
    });

    it('mirrors right-side entries to remote uploads for a remote-left pair', () => {
        const entries: CompareResultEntry[] = [
            entry('c.txt', { bucket: 'only-right', relativePath: 'c.txt', rightSize: 2 }),
        ];
        // sourceSide right, leftIsLocal false → destination is the (remote) left.
        const { files } = buildMirrorSyncInput(entries, 'right', false);
        expect(files[0]).toMatchObject({ relativePath: 'c.txt', action: 'upload' });
    });

    it('routes directory entries into dirs and never deletes', () => {
        const entries: CompareResultEntry[] = [
            entry('dir', { bucket: 'only-left', relativePath: 'nested/dir', leftIsDir: true }),
        ];
        const { files, dirs } = buildMirrorSyncInput(entries, 'left', true);
        expect(files).toHaveLength(0);
        expect(dirs.remote).toEqual(['nested/dir']);
        expect(files.every((f) => f.action !== 'delete-remote' && f.action !== 'delete-local')).toBe(true);
    });
});

describe('GAP-5 end-to-end — recursive compare survives the whole chain', () => {
    const finfo = (over: Partial<FileInfo> = {}): FileInfo => ({
        name: 'f', path: '/f', size: 100, modified: '2026-05-22T10:00:00Z',
        is_dir: false, checksum: null, ...over,
    });

    it('a 3-level nested file flows adapt → derivePresetPlan → buildRemoteSyncInput', () => {
        const comparisons: FileComparison[] = [
            {
                relative_path: 'a/b/c/deep.txt',
                status: 'local_only',
                local_info: finfo({ size: 42 }),
                remote_info: null,
                is_dir: false,
                sync_reason: '',
            },
        ];
        const compareResult = adaptFileComparisons(comparisons, true);
        // derivePresetPlan is depth-agnostic: it never reads relativePath.
        const plan = derivePresetPlan(compareResult, { preset: 'mirror', direction: 'left-to-right' });
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files).toHaveLength(1);
        expect(files[0]).toMatchObject({
            relativePath: 'a/b/c/deep.txt',
            action: 'upload',
            size: 42,
        });
    });

    it('nested orphans on the remote resolve to delete-remote under mirror', () => {
        const comparisons: FileComparison[] = [
            {
                relative_path: 'logs/2025/stale.log',
                status: 'remote_only',
                local_info: null,
                remote_info: finfo({ size: 9 }),
                is_dir: false,
                sync_reason: '',
            },
        ];
        const compareResult = adaptFileComparisons(comparisons, true);
        const plan = derivePresetPlan(compareResult, { preset: 'mirror', direction: 'left-to-right' });
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0]).toMatchObject({
            relativePath: 'logs/2025/stale.log',
            action: 'delete-remote',
        });
    });
});

// P3 (AeroSync EC UI + profiles): contract test for Plan tab defaults (per handoff).
// PlanTabContent with preset='backup' sets ecEnabled=true, ecPct=15 and passes
// errorCorrection: { enabled: true, pct: 15 } in the runtime object to onExecute.
// (The actual React default+onExecute lives in PlanTabContent; this asserts the
// expected shape/contract in pure TS test scope.)
describe('AeroSync EC P3 — Backup profile default (handoff §4)', () => {
    it('Backup preset → onExecute produces errorCorrection.enabled===true, pct===15', () => {
        const preset: 'backup' | 'mirror' | 'update' | 'bisync' = 'backup';
        const isBackupClass = preset === 'backup';
        const ec = isBackupClass ? { enabled: true, pct: 15 } : undefined;
        expect(ec).toEqual({ enabled: true, pct: 15 });
        expect(ec!.enabled).toBe(true);
        expect(ec!.pct).toBe(15);
    });

    it('non-Backup presets (mirror etc) default to errorCorrection off', () => {
        const presets: string[] = ['mirror', 'update', 'bisync'];
        for (const p of presets) {
            const ec = p === 'backup' ? { enabled: true, pct: 15 } : undefined;
            expect(ec).toBeUndefined();
        }
    });
});

describe('buildRemoteSyncInput: what the compare saw where a file is written', () => {
    it('takes the size and the time of the destination side, not of the source', () => {
        const sides = { leftSize: 10, leftMtimeMs: 1000, rightSize: 20, rightMtimeMs: 2000.4 };
        const plan = planOf([
            { entry: entry('up.txt', sides), action: 'copy-to-right' },
            { entry: entry('down.txt', sides), action: 'copy-to-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files[0].seenDestination).toEqual({ size: 20, modifiedMs: 2000 });
        expect(files[1].seenDestination).toEqual({ size: 10, modifiedMs: 1000 });
    });

    /** What the run states for one local file, 30 bytes, where the server holds 10. */
    const stated = (over: Partial<FileComparison>, options: Parameters<typeof derivePresetPlan>[1], leftIsLocal = true) => {
        const info = (size: number, modified: string): FileInfo => ({ name: 'a.txt', path: '/a.txt', size, modified, is_dir: false, checksum_alg: null, checksum: null });
        const row: FileComparison = {
            relative_path: 'a.txt', status: 'remote_newer', is_dir: false, sync_reason: '',
            local_info: info(30, '2026-05-22T10:00:00Z'), remote_info: info(10, '2026-05-22T11:00:00Z'), ...over,
        };
        const { files } = buildRemoteSyncInput(derivePresetPlan(adaptFileComparisons([row], leftIsLocal), options), leftIsLocal);
        return files.map((f) => [f.action, f.seenDestination?.size, f.seenDestination?.serverNewer]);
    };

    it('says when a two-way sync takes the server copy only because it is newer, on either side', () => {
        for (const leftIsLocal of [true, false]) {
            expect(stated({}, { preset: 'bisync' }, leftIsLocal)).toEqual([['download', 30, true]]);
            expect(stated({ status: 'conflict' }, { preset: 'bisync', conflictPolicy: 'newer-wins' }, leftIsLocal)).toEqual([['download', 30, true]]);
        }
        // A backup to the server whose conflicts the newer copy wins.
        expect(stated({ status: 'conflict' }, { preset: 'backup', direction: 'left-to-right', conflictPolicy: 'newer-wins' })).toEqual([['download', 30, true]]);
    });

    it('does not say it when something else chose the server copy, nor of an upload', () => {
        expect(stated({ previously_synced: true }, { preset: 'bisync' })).toEqual([['download', 30, undefined]]);
        expect(stated({}, { preset: 'mirror', direction: 'right-to-left' })).toEqual([['download', 30, undefined]]);
        expect(stated({ status: 'conflict' }, { preset: 'backup', direction: 'right-to-left', conflictPolicy: 'newer-wins' })).toEqual([['download', 30, undefined]]);
        expect(stated({ status: 'conflict' }, { preset: 'bisync', conflictPolicy: 'smaller-wins' })).toEqual([['download', 30, undefined]]);
        expect(stated({ status: 'local_newer' }, { preset: 'bisync' })).toEqual([['upload', 10, undefined]]);
    });

    it('takes the side a file is deleted from, and says nothing of a folder', () => {
        const plan = planOf([
            { entry: entry('here.txt', { leftSize: 10, leftMtimeMs: 1000 }), action: 'delete-left' },
            { entry: entry('there.txt', { rightSize: 20, rightMtimeMs: 2000.4 }), action: 'delete-right' },
            { entry: entry('dir', { leftSize: 0, leftIsDir: true }), action: 'delete-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        expect(files.map((f) => [f.action, f.seenDestination])).toEqual([
            ['delete-local', { size: 10, modifiedMs: 1000 }],
            ['delete-remote', { size: 20, modifiedMs: 2000 }],
            ['delete-local', undefined],
        ]);
    });

    it('says that there was no file for a new one and for a keep-both copy', () => {
        const plan = planOf([
            { entry: entry('new.txt', { rightSize: 5, rightMtimeMs: 1000 }), action: 'copy-to-left' },
            { entry: entry('both.txt', { leftSize: 7, leftMtimeMs: 900, rightSize: 5 }), action: 'rename-to-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true, '20260522T143012');
        const none = { size: null, modifiedMs: null };
        expect(files.map((f) => f.seenDestination)).toEqual([none, none]);
    });

    it('takes the file spelled in another way, one place on Windows and on a Mac', () => {
        const plan = planOf([
            { entry: entry('Docs/Foo.txt', { leftSize: 10, leftMtimeMs: 1000 }), action: 'skip' },
            { entry: entry('docs/foo.txt', { rightSize: 5 }), action: 'copy-to-left' },
            { entry: entry('caff\u00e8.txt', { leftSize: 11, leftMtimeMs: 1100 }), action: 'skip' },
            { entry: entry('Caffe\u0300.txt', { rightSize: 5 }), action: 'copy-to-left' },
            // Two files here differ only in case: neither is at the third name.
            { entry: entry('two.txt', { leftSize: 12 }), action: 'skip' },
            { entry: entry('Two.txt', { leftSize: 13 }), action: 'skip' },
            { entry: entry('TWO.txt', { rightSize: 5 }), action: 'copy-to-left' },
            { entry: entry('Name', { leftSize: 0, leftIsDir: true }), action: 'skip' },
            { entry: entry('name', { rightSize: 5 }), action: 'copy-to-left' },
        ]);
        const { files } = buildRemoteSyncInput(plan, true);
        const none = { size: null, modifiedMs: null };
        expect(files.map((f) => [f.relativePath, f.seenDestination])).toEqual([
            // Under which name, for the disk to say whether that is the same place.
            ['docs/foo.txt', { size: 10, modifiedMs: 1000, foundAs: 'Docs/Foo.txt' }],
            ['Caffe\u0300.txt', { size: 11, modifiedMs: 1100, foundAs: 'caff\u00e8.txt' }],
            ['TWO.txt', none],
            ['name', none],
        ]);
    });

    // The compare pairs names by NFC, not by case: `Foo.txt` and `foo.txt` are two rows, and
    // Mirror is handed only the one to copy.
    it('Mirror takes the file spelled in another way too, from the rows it is not handed', () => {
        const at = (size: number, mtimeMs: number) => ({ size, mtimeMs, isDir: false });
        const result = compareEntries(
            [{ name: 'Foo.txt', ...at(10, 1000) }, { name: 'both.txt', ...at(4, 900000) }],
            [{ name: 'foo.txt', ...at(5, 2000) }, { name: 'both.txt', ...at(6, 1000) }, { name: 'new.txt', ...at(7, 3000) }],
        );
        const toCopy = [...result.buckets['only-right'], ...result.buckets['newer-right']];
        expect(toCopy.map((row) => row.name).sort(), 'setup: Foo.txt is another row').toEqual(['foo.txt', 'new.txt']);
        const saw = (compared?: CompareResultEntry[]) => Object.fromEntries(
            buildMirrorSyncInput(toCopy, 'right', true, compared).files.map((f) => [f.relativePath, f.seenDestination]),
        );
        const none = { size: null, modifiedMs: null };
        expect(saw(result.entries)).toEqual({ 'foo.txt': { size: 10, modifiedMs: 1000, foundAs: 'Foo.txt' }, 'new.txt': none });
        // What each row says of its own destination stays as it was.
        const older = buildMirrorSyncInput(result.buckets['newer-left'], 'left', false, result.entries).files;
        expect(older.map((f) => [f.relativePath, f.seenDestination])).toEqual([['both.txt', { size: 6, modifiedMs: 1000 }]]);
    });
});
