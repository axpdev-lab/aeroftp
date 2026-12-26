// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * DuplicateFinderDialog Component
 * Modal dialog for finding and managing duplicate files within a directory.
 * Scans via Tauri command, displays grouped results with checkboxes,
 * and allows batch deletion of selected duplicates.
 *
 * @since v2.1.0
 */

import * as React from 'react';
import { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { Search, X, Trash2, CheckCircle, AlertCircle, Loader2, Copy, FileX, Check, ExternalLink, FolderOpen, RefreshCw } from 'lucide-react';
import { useTranslation } from '../i18n';
import { formatBytes } from '../utils/formatters';
import { DuplicateGroup } from '../types/aerofile';
import { Checkbox } from './ui/Checkbox';
import { useDraggableModal } from '../hooks/useDraggableModal';
import { useClipboardCopy } from '../hooks/useClipboardCopy';
import { useGuardedClose } from '../hooks/useGuardedClose';
import { MODAL_Z } from '../utils/modalLayers';
import { ImageThumbnail } from './ImageThumbnail';
import { signatureOf } from '../utils/thumbnailCache';

/** Extensions ImageThumbnail can render, i.e. what is worth a preview square. */
const PREVIEWABLE_IMAGE = /\.(jpe?g|png|gif|svg|webp|bmp|ico)$/i;
const isPreviewableImage = (name: string): boolean => PREVIEWABLE_IMAGE.test(name);

/** Payload of the backend's `duplicate-scan-progress` event (filesystem.rs). */
export interface DuplicateScanProgress {
  scan_id: string;
  phase: 'walk' | 'analyze';
  files_scanned: number;
  dirs_scanned: number;
  bytes_scanned: number;
  max_depth: number;
  files_processed: number;
  files_total: number;
  bytes_processed?: number;
  bytes_total?: number;
  files_skipped: number;
  current_path: string;
}

export interface ScanProgressCounters {
  filesLabel: string;
  bytesLabel: string;
}

/**
 * Formats the file and byte counters for the scan progress strip.
 *
 * During `analyze`, the file count is shown once as `processed / total`
 * instead of repeating the folder total next to `files_scanned` (Discussion #347),
 * and bytes show `processed / total` whenever the analysis total is known.
 */
export function formatScanProgressCounters(
  progress: DuplicateScanProgress | null,
): ScanProgressCounters {
  const isAnalyze = progress?.phase === 'analyze';
  const filesTotal = progress?.files_total ?? 0;
  const filesLabel = isAnalyze && filesTotal > 0
    ? `${Math.min(progress!.files_processed, filesTotal).toLocaleString()} / ${filesTotal.toLocaleString()}`
    : (progress?.files_scanned ?? 0).toLocaleString();

  const bytesTotal = progress?.bytes_total ?? 0;
  const bytesProcessed = progress?.bytes_processed ?? 0;
  const bytesLabel = isAnalyze && bytesTotal > 0
    ? `${formatBytes(Math.min(bytesProcessed, bytesTotal))} / ${formatBytes(bytesTotal)}`
    : formatBytes(progress?.bytes_scanned ?? 0);

  return { filesLabel, bytesLabel };
}

/** m:ss, or h:mm:ss once a scan has been running that long. */
const formatElapsed = (ms: number): string => {
  const total = Math.floor(ms / 1000);
  const s = total % 60;
  const m = Math.floor(total / 60) % 60;
  const h = Math.floor(total / 3600);
  const mm = String(m).padStart(2, '0');
  const ss = String(s).padStart(2, '0');
  return h > 0 ? `${h}:${mm}:${ss}` : `${m}:${ss}`;
};

interface DuplicateFinderDialogProps {
  isOpen: boolean;
  scanPath: string;
  onClose: () => void;
  /**
   * Deletes the given paths. It must NOT ask the user anything: this dialog owns
   * the confirmation, and a second prompt raised by the caller is exactly the
   * deadlock of #537 — it renders behind this modal, unreachable behind its
   * backdrop, while the promise it gates never settles.
   */
  onDeleteFiles: (paths: string[]) => Promise<void>;
  /**
   * The app's "confirm before delete" setting. It governs *this* dialog's own
   * confirmation; when it is off the delete runs straight away.
   */
  confirmBeforeDelete?: boolean;
  /**
   * Opens one file in the app's preview, where it can also be edited. Given, the
   * rows grow a clickable thumbnail; omitted, they do not.
   */
  onPreviewFile?: (path: string, size?: number) => void;
}

/** Extract the filename from a full path */
const getFileName = (path: string): string => {
  const sep = path.includes('\\') ? '\\' : '/';
  const parts = path.split(sep);
  return parts[parts.length - 1] || path;
};

/** Extract the directory portion from a full path */
const getDirectory = (path: string): string => {
  const sep = path.includes('\\') ? '\\' : '/';
  const lastIdx = path.lastIndexOf(sep);
  return lastIdx >= 0 ? path.substring(0, lastIdx) : '';
};

/**
 * Copy affordance for one row value. One hook instance per button, so the tick
 * lands on the button that was pressed and not on every copy in the list.
 *
 * Ehud asked for these because reading a duplicate's folder off the screen with
 * an OCR app was the only way to go compare the two files outside AeroFTP.
 */
const RowCopyButton: React.FC<{ value: string; label: string }> = ({ value, label }) => {
  const { copied, copy } = useClipboardCopy();
  return (
    <button
      type="button"
      onClick={(e) => { e.stopPropagation(); void copy(value); }}
      title={label}
      aria-label={label}
      className="shrink-0 p-1 rounded text-gray-400 hover:text-blue-500 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
    >
      {copied ? <Check size={12} className="text-green-500" /> : <Copy size={12} />}
    </button>
  );
};

type KeepPolicy = 'shortestName' | 'smallest' | 'largest' | 'firstFound';

/**
 * Which member of a group to keep, by policy.
 *
 * `smallest`/`largest` fall back to the scan order when the backend did not
 * report sizes to order by: the engine returns members in walk order, which is
 * stable but not meaningful, so the honest answer there is "the first one".
 *
 * These two were called `oldest`/`newest` while ordering by size, which is what
 * the labels and this code have always done. The names were the only thing that
 * said otherwise, and they said it to every translator and every reviewer who
 * read the option list: a review of this PR proposed "fixing" four locales to
 * say oldest and newest, which would have made the label disagree with the file
 * the policy actually keeps.
 */
export function keeperOf(group: DuplicateGroup, policy: KeepPolicy): string | undefined {
  const files = group.files;
  if (files.length === 0) return undefined;
  const nameOf = (p: string) => getFileName(p);
  switch (policy) {
    case 'shortestName':
      // " (copy)", " (1)", " - Copy" — the derived file is the longer name
      // almost every time, so the shortest is the likeliest original.
      return files.reduce((best, cur) =>
        nameOf(cur).length < nameOf(best).length ? cur : best);
    case 'smallest':
    case 'largest': {
      const sizes = group.file_sizes;
      if (!sizes || sizes.length !== files.length) return files[0];
      // The command reports sizes, not mtimes, so these order by size.
      let bestIdx = 0;
      for (let i = 1; i < files.length; i++) {
        const better = policy === 'largest' ? sizes[i] > sizes[bestIdx] : sizes[i] < sizes[bestIdx];
        if (better) bestIdx = i;
      }
      return files[bestIdx];
    }
    case 'firstFound':
    default:
      return files[0];
  }
}

/** Smallest and largest of a non-empty list, in one pass and without a spread. */
export function extentOf(values: number[]): [number, number] {
  let min = values[0];
  let max = values[0];
  for (let i = 1; i < values.length; i++) {
    if (values[i] < min) min = values[i];
    if (values[i] > max) max = values[i];
  }
  return [min, max];
}

/** Every copy except each group's keeper. */
export function selectionForPolicy(groups: DuplicateGroup[], policy: KeepPolicy): Set<string> {
  const selected = new Set<string>();
  for (const group of groups) {
    const keeper = keeperOf(group, policy);
    for (const file of group.files) if (file !== keeper) selected.add(file);
  }
  return selected;
}

/**
 * A hash for reading, not for comparing byte-for-byte.
 *
 * Ehud's point on #347: 128 bits is past any collision anyone will meet, and a
 * 64-hex-digit string on every row is a wall. The full value stays one hover or
 * one copy away — and, importantly, stays the grouping key in the engine: there
 * is no reason to weaken the key of an operation that deletes files when the
 * digest has already been computed in full.
 */
export const SHORT_HASH_HEX = 32;
export function shortHash(hash: string): string {
  return /^[0-9a-f]+$/i.test(hash) && hash.length > SHORT_HASH_HEX
    ? `${hash.slice(0, SHORT_HASH_HEX)}…`
    : hash;
}

/**
 * Drops files failing `keep` while keeping parallel `file_hashes` and
 * `file_sizes` aligned and discarding groups left with fewer than two copies.
 */
export function pruneDuplicateGroups(
  groups: DuplicateGroup[],
  keep: (path: string) => boolean,
): DuplicateGroup[] {
  const updatedGroups: DuplicateGroup[] = [];
  for (const group of groups) {
    // `file_hashes` and `file_sizes` are parallel to `files`; filtering
    // one and not the others would silently shift every row's hash and
    // size by the number of copies removed above it.
    const kept = group.files
      .map((f, i) => ({ f, i }))
      .filter(({ f }) => keep(f));
    if (kept.length > 1) {
      updatedGroups.push({
        ...group,
        size: group.file_sizes ? group.file_sizes[kept[0].i] : group.size,
        files: kept.map(({ f }) => f),
        file_hashes: group.file_hashes ? kept.map(({ i }) => group.file_hashes![i]) : undefined,
        file_sizes: group.file_sizes ? kept.map(({ i }) => group.file_sizes![i]) : undefined,
      });
    }
  }
  return updatedGroups;
}

/**
 * Intersects a selection set with the paths currently belonging to `groups` so
 * no orphaned path from a dropped group can stay counted or reach delete.
 */
export function retainVisibleSelection(
  selected: Set<string>,
  groups: DuplicateGroup[],
): Set<string> {
  const visible = new Set<string>();
  for (const group of groups) {
    for (const file of group.files) visible.add(file);
  }
  const retained = new Set<string>();
  for (const path of selected) {
    if (visible.has(path)) retained.add(path);
  }
  return retained;
}

/**
 * Reconciles the selection set after a delete or refresh prunes `groups`:
 * removes `droppedPaths` and intersects the remaining ticks with `survivingGroups`
 * so ticks on surviving rows stay intact while ticks on dropped groups vanish.
 */
export function reconcileSelectionAfterPrune(
  selected: Set<string>,
  survivingGroups: DuplicateGroup[],
  droppedPaths: Iterable<string>,
): Set<string> {
  const dropped = new Set(droppedPaths);
  const withoutDropped = new Set<string>();
  for (const path of selected) {
    if (!dropped.has(path)) withoutDropped.add(path);
  }
  return retainVisibleSelection(withoutDropped, survivingGroups);
}

/** Per-path status returned by `filter_existing_local_paths` (filesystem.rs). */
export type LocalPathCheckStatus =
  | { status: 'present'; path: string; size: number }
  | { status: 'missing'; path: string }
  | { status: 'unverified'; path: string };

export interface RefreshEvaluation {
  nextGroups: DuplicateGroup[];
  droppedPaths: Set<string>;
  missingCount: number;
  changedCount: number;
  unverifiedCount: number;
}

/**
 * Classifies per-path refresh statuses against the current duplicate groups:
 * - `missing`: dropped from groups and selection;
 * - `present` whose current byte size differs from scan-time size: treated as
 *   changed and dropped from groups and selection;
 * - `unverified` (e.g. permission error): kept in groups and counted separately
 *   so it is neither dropped nor reported as verified.
 */
export function evaluateRefreshStatuses(
  groups: DuplicateGroup[],
  statuses: LocalPathCheckStatus[],
): RefreshEvaluation {
  const byPath = new Map<string, LocalPathCheckStatus>();
  for (const entry of statuses) {
    byPath.set(entry.path, entry);
  }

  const missingPaths = new Set<string>();
  const changedPaths = new Set<string>();
  const unverifiedPaths = new Set<string>();

  for (const group of groups) {
    for (let i = 0; i < group.files.length; i++) {
      const filePath = group.files[i];
      const entry = byPath.get(filePath);
      if (!entry) continue;
      if (entry.status === 'missing') {
        missingPaths.add(filePath);
      } else if (entry.status === 'unverified') {
        unverifiedPaths.add(filePath);
      } else {
        const expectedSize = group.file_sizes?.[i] ?? group.size;
        if (entry.size !== expectedSize) {
          changedPaths.add(filePath);
        }
      }
    }
  }

  const droppedPaths = new Set<string>([...missingPaths, ...changedPaths]);
  const nextGroups = pruneDuplicateGroups(groups, (f) => !droppedPaths.has(f));

  return {
    nextGroups,
    droppedPaths,
    missingCount: missingPaths.size,
    changedCount: changedPaths.size,
    unverifiedCount: unverifiedPaths.size,
  };
}

export const DuplicateFinderDialog: React.FC<DuplicateFinderDialogProps> = ({
  isOpen,
  scanPath,
  onClose,
  onDeleteFiles,
  confirmBeforeDelete = true,
  onPreviewFile,
}) => {
  const t = useTranslation();
  const modalDrag = useDraggableModal();

  const [groups, setGroups] = useState<DuplicateGroup[]>([]);
  const [isScanning, setIsScanning] = useState(false);
  const [isDeleting, setIsDeleting] = useState(false);
  const [isRefreshing, setIsRefreshing] = useState(false);
  const [refreshNotice, setRefreshNotice] = useState<
    | { kind: 'summary'; missing: number; changed: number; unverified: number }
    | { kind: 'upToDate' }
    | { kind: 'error'; message: string }
    | null
  >(null);
  const [error, setError] = useState<string | null>(null);
  // Inline confirmation dialog state (replaces window.confirm for styled UX)
  const [pendingDeleteConfirm, setPendingDeleteConfirm] = useState(false);
  // Set of file paths selected for deletion
  const [selectedPaths, setSelectedPaths] = useState<Set<string>>(new Set());
  // Mode: 'exact' (default, byte-identical) or 'non-identical' (consumes shared engine)
  const [mode, setMode] = useState<'exact' | 'non-identical'>('exact');
  // What the backend is chewing through, and for how long. A scan over a photo
  // library is long enough that a bare spinner cannot be told apart from a hang.
  const [progress, setProgress] = useState<DuplicateScanProgress | null>(null);
  const [elapsedMs, setElapsedMs] = useState(0);
  // Show the hash behind each row. Off by default: it is diagnostic, and it is
  // the reason a group exists rather than something to act on.
  const [showHashes, setShowHashes] = useState(false);
  // 'similarity' is the default (Ehud on #347: the order by wasted space puts
  // first images that only look alike). 'waste' is biggest reclaimable space
  // first; 'similarity' puts exact groups, then the closest fuzzy groups first.
  const [sortBy, setSortBy] = useState<'waste' | 'similarity' | 'sizeSpread'>('similarity');
  // Which copy a group starts out keeping. The dialog used to decide this and
  // then refuse to let it be changed; it is now only a starting point, and every
  // row can be ticked. 'shortestName' is the default because " (copy)" and
  // " (1)" make the derived file the longer name almost every time (#347).
  const [keepPolicy, setKeepPolicy] = useState<KeepPolicy>('shortestName');
  // Read by `scan` through this ref rather than through its dependency list.
  // The effect that runs `scan` keys off the callback's identity, on purpose, so
  // that changing the mode or the fuzzy threshold re-scans: adding `keepPolicy`
  // to those dependencies would turn a dropdown into a full filesystem walk.
  // The ref gives Retry the policy in force now without that.
  const keepPolicyRef = useRef(keepPolicy);
  const scanSequenceRef = useRef(0);
  const activeScanIdRef = useRef<string | null>(null);
  useEffect(() => {
    keepPolicyRef.current = keepPolicy;
  }, [keepPolicy]);
  const refreshSequenceRef = useRef(0);
  const isRefreshingRef = useRef(false);
  const groupsRef = useRef(groups);
  useEffect(() => {
    groupsRef.current = groups;
  }, [groups]);
  // The fuzzy cutoff, applied only in non-identical mode. null = engine defaults
  // (raster <=10, text <=3, other <=100), which is what every scan used before.
  const [threshold, setThreshold] = useState<number | null>(null);
  // Committed separately from the input so typing does not restart the scan on
  // every keystroke; the scan re-runs when this changes.
  const [appliedThreshold, setAppliedThreshold] = useState<number | null>(null);

  // Scan for duplicates when the dialog opens
  const scan = useCallback(async () => {
    const scanId = `duplicate-${Date.now()}-${++scanSequenceRef.current}`;
    activeScanIdRef.current = scanId;
    refreshSequenceRef.current += 1;
    isRefreshingRef.current = false;
    setIsScanning(true);
    setIsRefreshing(false);
    setRefreshNotice(null);
    setError(null);
    setGroups([]);
    setSelectedPaths(new Set());
    setProgress(null);
    setElapsedMs(0);

    try {
      const result = await invoke<DuplicateGroup[]>('find_duplicate_files', {
        path: scanPath,
        mode: mode,
        // Only meaningful for the fuzzy engine; null keeps its per-modality defaults.
        distance: mode === 'non-identical' ? appliedThreshold : null,
        scanId,
      });
      if (activeScanIdRef.current !== scanId) return;
      setGroups(result);

      if (mode === 'exact') {
        // Exact mode ticks every copy but the one the keep policy picks. The
        // copies are byte-identical, so which one survives is a question about
        // names and dates rather than about content.
        setSelectedPaths(selectionForPolicy(result, keepPolicyRef.current));
      } else {
        // Non-identical mode: NEVER auto-select. The members are not the same
        // file, so nothing here may be pre-ticked for deletion.
        setSelectedPaths(new Set());
      }
    } catch (err) {
      if (activeScanIdRef.current !== scanId) return;
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (activeScanIdRef.current === scanId) setIsScanning(false);
    }
  }, [scanPath, mode, appliedThreshold]);

  useEffect(() => {
    if (isOpen) {
      scan();
    } else {
      activeScanIdRef.current = null;
      refreshSequenceRef.current += 1;
      isRefreshingRef.current = false;
      // Reset state when dialog closes
      setGroups([]);
      setSelectedPaths(new Set());
      setError(null);
      setIsScanning(false);
      setIsDeleting(false);
      setIsRefreshing(false);
      setRefreshNotice(null);
      setPendingDeleteConfirm(false);
    }
    // Note: `scan` depends on `mode` and on the applied fuzzy threshold, so
    // changing either re-runs this effect and re-scans. No separate effect.
  }, [isOpen, scan]);

  // Backend progress. Subscribed for the dialog's whole open lifetime rather
  // than per scan, so a tick that arrives between two scans cannot be missed.
  useEffect(() => {
    if (!isOpen) return;
    let unlisten: UnlistenFn | null = null;
    let cancelled = false;
    listen<DuplicateScanProgress>('duplicate-scan-progress', (e) => {
      if (e.payload.scan_id !== activeScanIdRef.current) return;
      setProgress(e.payload);
    }).then((fn) => {
      if (cancelled) fn();
      else unlisten = fn;
    });
    return () => {
      cancelled = true;
      if (unlisten) unlisten();
    };
  }, [isOpen]);

  // The clock. Ticking here rather than off the backend events keeps it moving
  // during a long single file, which is exactly when the user starts to wonder
  // whether the scan is stuck.
  useEffect(() => {
    if (!isScanning) return;
    const startedAt = Date.now();
    setElapsedMs(0);
    const id = setInterval(() => setElapsedMs(Date.now() - startedAt), 250);
    return () => clearInterval(id);
  }, [isScanning]);

  // Hide scrollbars when dialog is open (WebKitGTK fix)
  useEffect(() => {
    if (isOpen) {
      document.documentElement.classList.add('modal-open');
      return () => { document.documentElement.classList.remove('modal-open'); };
    }
  }, [isOpen]);

  // Route Escape through the shared modal stack so overlays opened on top
  // (UniversalPreview fullscreen image viewer, or the inline delete confirm)
  // consume Escape first without closing Find Duplicates underneath (#347).
  useGuardedClose({
    guard: null,
    onClose,
    backdrop: 'never',
    escape: isOpen,
  });
  useGuardedClose({
    guard: null,
    onClose: () => setPendingDeleteConfirm(false),
    backdrop: 'never',
    escape: isOpen && pendingDeleteConfirm,
  });

  // Re-check only the already-detected duplicate paths on disk without
  // walking or re-hashing the whole folder (#347).
  const refreshDuplicates = useCallback(async () => {
    if (isScanning || isDeleting || isRefreshingRef.current || pendingDeleteConfirm) return;
    const paths = Array.from(new Set(groupsRef.current.flatMap((g) => g.files)));
    if (paths.length === 0) return;

    const scanIdAtStart = activeScanIdRef.current;
    const seq = ++refreshSequenceRef.current;
    isRefreshingRef.current = true;
    setIsRefreshing(true);
    setRefreshNotice(null);

    try {
      const statuses = await invoke<LocalPathCheckStatus[]>('filter_existing_local_paths', { paths });
      if (activeScanIdRef.current !== scanIdAtStart || refreshSequenceRef.current !== seq) return;

      const evaluated = evaluateRefreshStatuses(groupsRef.current, statuses);

      setGroups((current) => pruneDuplicateGroups(current, (f) => !evaluated.droppedPaths.has(f)));
      setSelectedPaths((prev) =>
        reconcileSelectionAfterPrune(prev, evaluated.nextGroups, evaluated.droppedPaths),
      );

      if (evaluated.missingCount === 0 && evaluated.changedCount === 0 && evaluated.unverifiedCount === 0) {
        setRefreshNotice({ kind: 'upToDate' });
      } else {
        setRefreshNotice({
          kind: 'summary',
          missing: evaluated.missingCount,
          changed: evaluated.changedCount,
          unverified: evaluated.unverifiedCount,
        });
      }
    } catch (err) {
      if (activeScanIdRef.current !== scanIdAtStart || refreshSequenceRef.current !== seq) return;
      // Keep the existing results and selection visible; surface refresh errors
      // inline in the summary bar so clicking Refresh retries without rescanning.
      setRefreshNotice({
        kind: 'error',
        message: err instanceof Error ? err.message : String(err),
      });
    } finally {
      if (refreshSequenceRef.current === seq) {
        isRefreshingRef.current = false;
        setIsRefreshing(false);
      }
    }
  }, [isScanning, isDeleting, pendingDeleteConfirm]);

  // Toggle a single file's selection
  const toggleFile = useCallback((path: string) => {
    setSelectedPaths(prev => {
      const next = new Set(prev);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  }, []);

  /**
   * Tick every copy except the one the keep policy picks — what the button
   * labelled "Select All Duplicates" actually did. It is now labelled that way.
   */
  const selectAllButOne = useCallback(() => {
    setSelectedPaths(selectionForPolicy(groups, keepPolicy));
  }, [groups, keepPolicy]);

  /**
   * Tick everything, including the copy the policy would have kept. Allowed:
   * "delete every copy of this" is a thing a user can mean, and the group guard
   * below makes them say so on purpose rather than by not noticing.
   */
  const selectAll = useCallback(() => {
    setSelectedPaths(new Set(groups.flatMap((g) => g.files)));
  }, [groups]);

  // Deselect everything
  const deselectAll = useCallback(() => {
    setSelectedPaths(new Set());
  }, []);

  // Invariant: a selected path must always belong to a visible group. Deriving
  // the visible intersection here defends the button count, confirmation prompt
  // and summary against any orphaned path that could ever fall out of `groups`.
  const visibleSelectedPaths = useMemo(
    () => retainVisibleSelection(selectedPaths, groups),
    [selectedPaths, groups],
  );

  /**
   * The groups where every single copy is ticked.
   *
   * This is the invariant the disabled first checkbox was protecting, and it was
   * protecting it by removing the choice: one file per group could not be ticked
   * at all, so a copy in the wrong folder, or the one actually named " (copy)",
   * was the one you could not delete (#347). Watching the invariant instead of
   * amputating the control gives the choice back and still refuses the accident.
   */
  const fullyTickedGroups = useMemo(
    () => groups.filter((g) => g.files.length > 0 && g.files.every((f) => visibleSelectedPaths.has(f))),
    [groups, visibleSelectedPaths],
  );

  const runDelete = useCallback(async () => {
    if (isRefreshingRef.current) return;
    setPendingDeleteConfirm(false);
    // Point-of-action defence: only paths belonging to a currently visible group
    // may reach `onDeleteFiles`, so an orphaned path can never be deleted.
    const paths = Array.from(retainVisibleSelection(selectedPaths, groupsRef.current));
    if (paths.length === 0) return;

    setIsDeleting(true);
    setRefreshNotice(null);
    try {
      await onDeleteFiles(paths);
      // Reconcile against whatever the state is NOW, not against the snapshot
      // this callback closed over. A delete of many files takes long enough for
      // a re-scan to land or the selection to move underneath it, and writing
      // back the captured `groups` would then discard the newer results and
      // clear a selection the user made after pressing the button.
      const deleted = new Set(paths);
      const survivingGroups = pruneDuplicateGroups(groupsRef.current, (f) => !deleted.has(f));
      setGroups((current) => pruneDuplicateGroups(current, (f) => !deleted.has(f)));
      // Drop deleted paths and any tick whose group ceased to exist, while
      // keeping later ticks on rows that still belong to a surviving group.
      setSelectedPaths((prev) => reconcileSelectionAfterPrune(prev, survivingGroups, deleted));
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      // A reject does not mean nothing was deleted: `onDeleteFiles` walks the
      // list, so it can fail partway with earlier paths already gone. Which ones
      // is not knowable from here, and keeping the old rows would leave the
      // dialog offering to delete files that no longer exist. Re-scanning is the
      // only answer that cannot be wrong.
      void scan();
    } finally {
      setIsDeleting(false);
    }
  }, [selectedPaths, onDeleteFiles, scan]);

  /**
   * The one confirmation in this flow. `confirmBeforeDelete` decides whether it
   * is raised at all; `onDeleteFiles` must not raise a second one (#537).
   */
  const handleDelete = useCallback(() => {
    if (visibleSelectedPaths.size === 0 || isRefreshing) return;
    // A selection that would leave a group with no copy at all is confirmed even
    // when `confirmBeforeDelete` is off: that setting is about the routine case,
    // and Select All deliberately produces the case that is not routine. The
    // guard used to be a hard `disabled` on the button instead, which made Select
    // All offer an action that could never be completed.
    if (!confirmBeforeDelete && fullyTickedGroups.length === 0) {
      void runDelete();
      return;
    }
    setPendingDeleteConfirm(true);
  }, [visibleSelectedPaths, isRefreshing, confirmBeforeDelete, fullyTickedGroups, runDelete]);

  // Summary calculations
  const summary = useMemo(() => {
    const totalGroups = groups.length;
    let totalDuplicates = 0;
    let wastedBytes = 0;

    if (mode === 'non-identical') {
      // Non-identical: "potential" waste only from user-selected files (nothing auto-selected)
      for (const group of groups) {
        for (const f of group.files) {
          if (visibleSelectedPaths.has(f)) {
            // count as potential dupe (size is group size, approximate)
            totalDuplicates += 1;
            wastedBytes += group.size;
          }
        }
      }
    } else {
      for (const group of groups) {
        const dupeCount = group.files.length - 1;
        totalDuplicates += dupeCount;
        wastedBytes += group.size * dupeCount;
      }
    }

    return { totalGroups, totalDuplicates, wastedBytes };
  }, [groups, mode, visibleSelectedPaths]);

  // The order the groups are shown in. The backend returns them by reclaimable
  // space; 'similarity' re-sorts by how alike the group's members actually are,
  // which is the question when deciding what is a real duplicate: byte-identical
  // groups (no fuzzy distance at all) first, then the closest signatures, then
  // the ones the threshold only just let in.
  /**
   * Largest minus smallest member, in bytes. 0 when sizes are unknown.
   *
   * One linear pass rather than `Math.max(...sizes)`: a spread pushes every
   * element onto the call stack, and a scan of a cache or a log directory can
   * hand this a group with more members than the stack has room for.
   */
  const sizeSpreadOf = (group: DuplicateGroup): number => {
    const sizes = group.file_sizes;
    if (!sizes || sizes.length < 2) return 0;
    const [min, max] = extentOf(sizes);
    return max - min;
  };

  const orderedGroups = useMemo(() => {
    if (sortBy === 'sizeSpread') {
      // Ehud's observation on #347: the pair that looked identical differed by a
      // few bytes, the pair that was clearly different differed by a third. The
      // spread does not replace the Hamming distance as the clustering metric —
      // a re-encode moves bytes a lot and the perceptual hash barely at all,
      // which is exactly the case worth catching — but as an ordering it puts
      // the "same picture, different encoder" groups first and the "same subject,
      // different picture" groups last.
      return [...groups].sort((a, b) => sizeSpreadOf(a) - sizeSpreadOf(b));
    }
    if (sortBy !== 'similarity') return groups;
    return [...groups].sort((a, b) => {
      const da = a.distance ?? -1;
      const db = b.distance ?? -1;
      if (da !== db) return da - db;
      // Same closeness: fall back to the reclaimable-space order.
      return b.size * (b.files.length - 1) - a.size * (a.files.length - 1);
    });
  }, [groups, sortBy]);

  const selectedCount = visibleSelectedPaths.size;

  const refreshNoticeText = useMemo(() => {
    if (!refreshNotice) return null;
    if (refreshNotice.kind === 'upToDate') return t('duplicates.refreshUpToDate');
    if (refreshNotice.kind === 'error') {
      return t('duplicates.refreshFailed', { error: refreshNotice.message });
    }
    const parts: string[] = [];
    if (refreshNotice.missing > 0) {
      parts.push(t('duplicates.refreshRemoved', { count: refreshNotice.missing }));
    }
    if (refreshNotice.changed > 0) {
      parts.push(t('duplicates.refreshChanged', { count: refreshNotice.changed }));
    }
    if (refreshNotice.unverified > 0) {
      parts.push(t('duplicates.refreshUnverified', { count: refreshNotice.unverified }));
    }
    return parts.join(' · ');
  }, [refreshNotice, t]);

  if (!isOpen) return null;

  return (
    <div className={`fixed inset-0 ${MODAL_Z.modal} flex items-center justify-center bg-black/50`}>
      <div
        {...modalDrag.panelProps}
        className="bg-white dark:bg-gray-800 rounded-lg shadow-xl w-[700px] max-h-[80vh] flex flex-col animate-scale-in"
        role="dialog"
        aria-label={t('duplicates.title')}
        aria-modal="true"
      >
        {/* Header */}
        <div {...modalDrag.dragHandleProps} className="flex items-center justify-between px-4 py-3 border-b border-gray-200 dark:border-gray-700 cursor-grab active:cursor-grabbing">
          <div className="flex items-center gap-2 min-w-0">
            <Search size={18} className="text-blue-500 shrink-0" />
            <span className="font-medium text-gray-900 dark:text-white truncate">
              {t('duplicates.title')}
            </span>
            <span
              className="text-xs text-gray-500 dark:text-gray-400 truncate max-w-[300px]"
              title={scanPath}
            >
              {scanPath}
            </span>
          </div>
          <button
            onClick={onClose}
            className="p-1 hover:bg-gray-100 dark:hover:bg-gray-700 rounded shrink-0"
          >
            <X size={18} className="text-gray-500" />
          </button>
        </div>

        {/* Mode toggle: Exact (byte-identical, default, auto-selects dupes) vs Non-identical (uses shared engine, no auto-select) */}
        <div className="flex items-center gap-2 px-4 py-2 border-b border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-800/50">
          <span className="text-xs text-gray-500 dark:text-gray-400 mr-1">{t('duplicates.modeLabel')}</span>
          <button
            disabled={isScanning || isDeleting}
            onClick={() => setMode('exact')}
            className={`px-3 py-1 text-xs rounded border transition-colors disabled:opacity-50 ${
              mode === 'exact'
                ? 'bg-blue-500 text-white border-blue-500'
                : 'bg-white dark:bg-gray-700 text-gray-700 dark:text-gray-300 border-gray-300 dark:border-gray-600 hover:bg-gray-100 dark:hover:bg-gray-600'
            }`}
          >
            {t('duplicates.modeExact')}
          </button>
          <button
            disabled={isScanning || isDeleting}
            onClick={() => setMode('non-identical')}
            className={`px-3 py-1 text-xs rounded border transition-colors disabled:opacity-50 ${
              mode === 'non-identical'
                ? 'bg-purple-500 text-white border-purple-500'
                : 'bg-white dark:bg-gray-700 text-gray-700 dark:text-gray-300 border-gray-300 dark:border-gray-600 hover:bg-gray-100 dark:hover:bg-gray-600'
            }`}
          >
            {t('duplicates.modeNonIdentical')}
          </button>
          <span className="ml-2 text-[10px] text-gray-400 dark:text-gray-500">
            {mode === 'non-identical' ? t('duplicates.modeNonIdenticalHint') : t('duplicates.modeExactHint')}
          </span>
        </div>

        {/* View controls: what order the groups come in, whether the hashes are
            visible, and — in fuzzy mode — how far apart two signatures may be
            and still be called duplicates. */}
        <div className="flex flex-wrap items-center gap-x-3 gap-y-2 px-4 py-2 border-b border-gray-200 dark:border-gray-700 text-xs">
          <label className="flex items-center gap-1.5 text-gray-500 dark:text-gray-400">
            {t('browser.sortBy')}
            <select
              value={sortBy}
              onChange={(e) => setSortBy(e.target.value as 'waste' | 'similarity' | 'sizeSpread')}
              className="px-1.5 py-0.5 rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-gray-700 dark:text-gray-200"
            >
              <option value="similarity">{t('duplicates.sortSimilarity')}</option>
              <option value="waste">{t('duplicates.sortWasted')}</option>
              <option value="sizeSpread">{t('duplicates.sortSizeSpread')}</option>
            </select>
          </label>

          <label className="flex items-center gap-1.5 text-gray-500 dark:text-gray-400">
            {t('duplicates.keepByDefault')}
            <select
              value={keepPolicy}
              onChange={(e) => setKeepPolicy(e.target.value as typeof keepPolicy)}
              className="px-1.5 py-0.5 rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-gray-700 dark:text-gray-200"
            >
              <option value="shortestName">{t('duplicates.keepShortestName')}</option>
              <option value="smallest">{t('duplicates.keepSmallest')}</option>
              <option value="largest">{t('duplicates.keepLargest')}</option>
              <option value="firstFound">{t('duplicates.keepFirstFound')}</option>
            </select>
          </label>

          {/* The label rides on the Checkbox itself: a bare <label> around it
              has no form control to point at, so clicking the text did nothing
              while the cursor promised otherwise. */}
          <Checkbox
            checked={showHashes}
            onChange={setShowHashes}
            label={t('duplicates.showHashes')}
            labelClassName="text-gray-500 dark:text-gray-400"
          />

          {mode === 'non-identical' && (
            <label className="flex items-center gap-1.5 text-gray-500 dark:text-gray-400">
              {t('duplicates.fuzzyCutoff')}
              <input
                type="number"
                min={0}
                max={200}
                value={threshold ?? ''}
                placeholder={t('duplicates.fuzzyCutoffPlaceholder') || 'auto'}
                disabled={isScanning || isDeleting}
                onChange={(e) => {
                  const raw = e.target.value.trim();
                  setThreshold(raw === '' ? null : Math.max(0, Math.min(200, Number(raw))));
                }}
                // Committed on blur or Enter, never per keystroke: each commit
                // re-runs the whole scan.
                onBlur={() => setAppliedThreshold(threshold)}
                onKeyDown={(e) => { if (e.key === 'Enter') setAppliedThreshold(threshold); }}
                className="w-16 px-1.5 py-0.5 rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-gray-700 dark:text-gray-200 disabled:opacity-50"
              />
              <span className="text-[10px] text-gray-400 dark:text-gray-500">
                {t('duplicates.fuzzyCutoffHint')}
              </span>
            </label>
          )}
        </div>

        {/* Scanning state: the counters the summary would have shown anyway,
            shown while they are still the only thing the user can act on. */}
        {isScanning && (
          <div className="flex flex-col items-center justify-center py-12 gap-3 px-8">
            <Loader2 size={32} className="animate-spin text-blue-500" />
            <span className="text-sm text-gray-600 dark:text-gray-400">
              {t('duplicates.scanning')}
            </span>

            {/* Determinate bar for the analysis pass, whose total is known;
                the walk has no denominator yet, so it stays indeterminate. */}
            {progress?.phase === 'analyze' && progress.files_total > 0 && (
              <div className="w-full max-w-sm h-1.5 rounded-full bg-gray-200 dark:bg-gray-700 overflow-hidden">
                <div
                  className="h-full bg-blue-500 transition-[width] duration-200"
                  style={{ width: `${Math.min(100, Math.round((progress.files_processed / progress.files_total) * 100))}%` }}
                />
              </div>
            )}

            {(() => {
              const counters = formatScanProgressCounters(progress);
              return (
                <div
                  data-testid="duplicates-scan-counters"
                  className="flex flex-wrap items-center justify-center gap-x-4 gap-y-1 text-xs text-gray-500 dark:text-gray-400"
                >
                  <span className="tabular-nums">⏱ {formatElapsed(elapsedMs)}</span>
                  <span className="tabular-nums" data-testid="duplicates-scan-files">
                    📄 {counters.filesLabel}
                  </span>
                  <span className="tabular-nums">
                    📁 {(progress?.dirs_scanned ?? 0).toLocaleString()}
                  </span>
                  {(progress?.max_depth ?? 0) > 0 && (
                    <span className="tabular-nums">↳ {progress?.max_depth}</span>
                  )}
                  <span className="tabular-nums" data-testid="duplicates-scan-bytes">
                    {counters.bytesLabel}
                  </span>
                  {(progress?.files_skipped ?? 0) > 0 && (
                    <span className="tabular-nums text-amber-600 dark:text-amber-400">
                      ⚠ {t('saveAll.skipped', { count: progress!.files_skipped })}
                    </span>
                  )}
                </div>
              );
            })()}

            {progress?.phase === 'walk' && progress.current_path && (
              <span className="max-w-full truncate text-[10px] text-gray-400 dark:text-gray-500" title={progress.current_path}>
                {progress.current_path}
              </span>
            )}
          </div>
        )}

        {/* Error state */}
        {!isScanning && error && (
          <div className="flex flex-col items-center justify-center py-16 gap-3">
            <AlertCircle size={32} className="text-red-500" />
            <span className="text-sm text-red-600 dark:text-red-400 text-center px-8">
              {error}
            </span>
            <button
              onClick={scan}
              className="mt-2 px-4 py-1.5 text-sm bg-blue-500 hover:bg-blue-600 text-white rounded"
            >
              {t('duplicates.retry')}
            </button>
          </div>
        )}

        {/* Empty state */}
        {!isScanning && !error && groups.length === 0 && (
          <div className="flex flex-col items-center justify-center py-16 gap-3">
            <CheckCircle size={32} className="text-green-500" />
            <span className="text-sm text-gray-600 dark:text-gray-400">
              {t('duplicates.noDuplicates')}
            </span>
            {refreshNotice?.kind === 'summary' && refreshNoticeText && (
              <span data-testid="duplicates-refresh-notice" className="text-xs text-green-600 dark:text-green-400">
                {refreshNoticeText}
              </span>
            )}
            {(progress?.files_skipped ?? 0) > 0 && (
              <span className="text-xs text-amber-600 dark:text-amber-400">
                {t('saveAll.skipped', { count: progress!.files_skipped })}
              </span>
            )}
          </div>
        )}

        {/* Results */}
        {!isScanning && !error && groups.length > 0 && (
          <>
            {/* Summary bar */}
            <div className="flex flex-wrap items-center gap-x-4 gap-y-2 px-4 py-2.5 bg-gray-50 dark:bg-gray-900/50 border-b border-gray-200 dark:border-gray-700 text-xs text-gray-600 dark:text-gray-400">
              <span className="flex items-center gap-1.5">
                <Copy size={13} className="text-blue-400" />
                {t('duplicates.groupsCount', { count: summary.totalGroups })}
              </span>
              <span className="flex items-center gap-1.5">
                <FileX size={13} className="text-orange-400" />
                {t('duplicates.duplicateFilesCount', { count: summary.totalDuplicates })}
              </span>
              <span className="flex items-center gap-1.5">
                <Trash2 size={13} className="text-red-400" />
                {formatBytes(summary.wastedBytes)} {mode === 'non-identical' ? t('duplicates.potentialWasteSelected') : t('duplicates.wasted')}
              </span>
              {(progress?.files_skipped ?? 0) > 0 && (
                <span className="text-amber-600 dark:text-amber-400">
                  ⚠ {t('saveAll.skipped', { count: progress!.files_skipped })}
                </span>
              )}
              <div className="ml-auto flex items-center gap-2 shrink-0">
                {refreshNotice && refreshNoticeText && (
                  <span
                    data-testid="duplicates-refresh-notice"
                    className={`text-[11px] max-w-[260px] truncate ${
                      refreshNotice.kind === 'error'
                        ? 'text-red-600 dark:text-red-400'
                        : refreshNotice.kind === 'summary' && refreshNotice.unverified > 0
                          ? 'text-amber-600 dark:text-amber-400'
                          : refreshNotice.kind === 'summary'
                            ? 'text-green-600 dark:text-green-400'
                            : 'text-gray-400 dark:text-gray-500'
                    }`}
                    title={refreshNoticeText}
                  >
                    {refreshNoticeText}
                  </span>
                )}
                <button
                  type="button"
                  data-testid="duplicates-refresh-btn"
                  onClick={() => void refreshDuplicates()}
                  disabled={isRefreshing || isScanning || isDeleting || pendingDeleteConfirm}
                  title={t('duplicates.refreshTooltip')}
                  aria-label={t('common.refresh')}
                  className="flex items-center gap-1.5 px-2.5 py-1 text-xs rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-800 text-gray-700 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
                >
                  <RefreshCw size={12} className={isRefreshing ? 'animate-spin' : ''} />
                  {t('common.refresh')}
                </button>
              </div>
            </div>

            {/* Groups list (scrollable) */}
            <div className="modal-scroll flex-1 overflow-y-auto px-4 py-3 space-y-4 min-h-0">
              {orderedGroups.map((group, groupIdx) => (
                <div
                  key={group.hash}
                  className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden"
                >
                  {/* Group header */}
                  <div className="flex items-center gap-2 px-3 py-2 bg-gray-100 dark:bg-gray-700/60 text-xs">
                    <Copy size={13} className="text-blue-400 shrink-0" />
                    <span className="font-medium text-gray-800 dark:text-gray-200">
                      {t('duplicates.group')} {groupIdx + 1}
                    </span>
                    <span className="text-gray-500 dark:text-gray-400">
                      &mdash; {getFileName(group.files[0])}
                    </span>
                    <span className="text-gray-400 dark:text-gray-500 ml-auto shrink-0">
                      {formatBytes(group.size)} &times; {t('duplicates.copiesCount', { count: group.files.length })}
                    </span>
                    {group.files.every((f) => visibleSelectedPaths.has(f)) && (
                      <span className="ml-2 px-1.5 py-0.5 text-[10px] rounded bg-amber-100 dark:bg-amber-900/40 text-amber-800 dark:text-amber-300 shrink-0">
                        {t('duplicates.everyCopyTicked')}
                      </span>
                    )}
                    {group.similarity && (
                      <span className="ml-2 px-1.5 py-0.5 text-[10px] rounded bg-purple-100 dark:bg-purple-900/40 text-purple-700 dark:text-purple-300 shrink-0">
                        {group.distance != null
                          ? t('duplicates.similarityDistance', { similarity: group.similarity, distance: group.distance })
                          : group.similarity}
                      </span>
                    )}
                  </div>

                  {/* File entries */}
                  <div className="divide-y divide-gray-100 dark:divide-gray-700/50">
                    {/* Computed once for the group, not once per row: inside the
                        map it rescanned the whole size list for every file. */}
                    {(() => {
                      const groupLargest = group.file_sizes?.length
                        ? extentOf(group.file_sizes)[1]
                        : undefined;
                      return group.files.map((filePath, fileIdx) => {
                      const isChecked = visibleSelectedPaths.has(filePath);
                      const isKept = !isChecked;
                      const fileName = getFileName(filePath);
                      const dirPath = getDirectory(filePath);
                      const fileSize = group.file_sizes?.[fileIdx];
                      // How much smaller this copy is than the largest in the
                      // group. The pair Ehud described as "clearly different"
                      // differed by a third; the pair that looked identical, by
                      // a rounding error.
                      const delta = fileSize != null && groupLargest != null && groupLargest !== fileSize
                        ? fileSize - groupLargest
                        : null;
                      // Exact mode: one BLAKE3 for the whole group. Fuzzy mode:
                      // this file's own signature, which is what explains why it
                      // was clustered with the others.
                      const rowHash = group.file_hashes?.[fileIdx] ?? (group.similarity ? null : group.hash);

                      return (
                        <div
                          key={filePath}
                          className={`flex items-start gap-3 px-3 py-2 cursor-pointer transition-colors ${
                            isChecked
                              ? 'bg-red-50/50 dark:bg-red-900/10 hover:bg-red-50 dark:hover:bg-red-900/20'
                              : 'bg-green-50/50 dark:bg-green-900/10 hover:bg-green-50 dark:hover:bg-green-900/20'
                          }`}
                        >
                          {/* Every copy can be ticked, including the one the
                              policy kept. Which one survives is the user's
                              call; the guard below refuses only the case where
                              none of them does. */}
                          <div className="mt-1 shrink-0">
                            <Checkbox
                              checked={isChecked}
                              onChange={() => toggleFile(filePath)}
                            />
                          </div>

                          {/* A square of the file itself. Deciding which of two
                              near-identical pictures to keep from their names
                              and byte counts alone is guesswork (#347). Click to
                              open it full size in the preview, where AeroImage
                              can edit it. */}
                          {onPreviewFile && isPreviewableImage(fileName) ? (
                            <button
                              type="button"
                              onClick={(e) => { e.stopPropagation(); onPreviewFile(filePath, fileSize ?? group.size); }}
                              title={t('contextMenu.preview')}
                              className="shrink-0 mt-0.5 rounded overflow-hidden border border-gray-200 dark:border-gray-600 hover:border-blue-400 transition-colors"
                            >
                              <ImageThumbnail
                                path={filePath}
                                name={fileName}
                                /* The dedupe command reports a content hash
                                   rather than an mtime, and a hash is the
                                   stronger half of the pair: a file whose bytes
                                   changed is a different entry even if its size
                                   and timestamp did not. Without either, the
                                   signature is null and the row is not cached. */
                                signature={signatureOf(fileSize, rowHash)}
                                cacheScope="dedupe"
                                fallbackIcon={<div className="w-10 h-10" />}
                                className="w-10 h-10 object-contain bg-gray-50 dark:bg-gray-900"
                              />
                            </button>
                          ) : null}

                          {/* File info, each line with its own copy button */}
                          <div className="flex-1 min-w-0">
                            <div className="flex items-center gap-1 min-w-0">
                              <span className="text-sm font-medium text-gray-900 dark:text-gray-100 truncate" title={fileName}>
                                {fileName}
                              </span>
                              <RowCopyButton value={fileName} label={t('contextMenu.copyName') || 'Copy Name'} />
                              {fileSize != null && (
                                <span className="shrink-0 ml-auto text-[11px] tabular-nums text-gray-500 dark:text-gray-400">
                                  {formatBytes(fileSize)}
                                  {delta != null && (
                                    <span className="ml-1 text-gray-400 dark:text-gray-500">
                                      ({formatBytes(delta)})
                                    </span>
                                  )}
                                </span>
                              )}
                            </div>
                            <div className="flex items-center gap-1 min-w-0">
                              <span className="text-xs text-gray-500 dark:text-gray-400 truncate" title={dirPath}>
                                {dirPath}
                              </span>
                              <RowCopyButton value={dirPath} label={t('contextMenu.copyPath') || 'Copy Path'} />
                            </div>
                            {showHashes && rowHash && (
                              <div className="flex items-center gap-1 min-w-0">
                                <span
                                  className="font-mono text-[10px] text-gray-400 dark:text-gray-500 truncate"
                                  title={rowHash}
                                >
                                  {group.similarity ? `${group.similarity}: ` : ''}{shortHash(rowHash)}
                                </span>
                                <RowCopyButton value={rowHash} label={t('common.copy') || 'Copy'} />
                              </div>
                            )}
                          </div>

                          {/* Open the file, or its folder, in the desktop's own
                              apps: comparing two candidates is what the user is
                              here to do, and it cannot be done in this dialog. */}
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              invoke('open_local_file', { path: filePath }).catch((err) => {
                                setError(err instanceof Error ? err.message : String(err));
                              });
                            }}
                            title={t('contextMenu.open') || 'Open'}
                            aria-label={t('contextMenu.open') || 'Open'}
                            className="shrink-0 mt-0.5 p-1 rounded text-gray-400 hover:text-blue-500 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                          >
                            <ExternalLink size={12} />
                          </button>
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              // the file, not its folder: the command reveals and
                              // selects it, which is the useful thing here.
                              invoke('open_in_file_manager', { path: filePath }).catch((err) => {
                                setError(err instanceof Error ? err.message : String(err));
                              });
                            }}
                            title={t('aeroShare.inbox.revealFile') || 'Show in folder'}
                            aria-label={t('aeroShare.inbox.revealFile') || 'Show in folder'}
                            className="shrink-0 mt-0.5 p-1 rounded text-gray-400 hover:text-blue-500 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                          >
                            <FolderOpen size={12} />
                          </button>

                          {/* Keep / delete badge */}
                          <span
                            className={`shrink-0 mt-0.5 px-2 py-0.5 text-[10px] font-medium rounded ${
                              isKept
                                ? 'bg-green-100 dark:bg-green-900/40 text-green-700 dark:text-green-300'
                                : 'bg-red-100 dark:bg-red-900/40 text-red-700 dark:text-red-300'
                            }`}
                          >
                            {isChecked ? t('duplicates.delete') : t('duplicates.keep')}
                          </span>
                        </div>
                      );
                      });
                    })()}
                  </div>
                </div>
              ))}
            </div>

            {/* Footer actions */}
            <div className="flex items-center justify-between px-4 py-3 border-t border-gray-200 dark:border-gray-700">
              <div className="flex items-center gap-2">
                <button
                  onClick={selectAllButOne}
                  className="px-3 py-1.5 text-xs text-gray-700 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 rounded border border-gray-300 dark:border-gray-600"
                >
                  {t('duplicates.selectAllButOne')}
                </button>
                <button
                  onClick={selectAll}
                  className="px-3 py-1.5 text-xs text-gray-700 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 rounded border border-gray-300 dark:border-gray-600"
                >
                  {t('duplicates.selectAll')}
                </button>
                <button
                  onClick={deselectAll}
                  className="px-3 py-1.5 text-xs text-gray-700 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 rounded border border-gray-300 dark:border-gray-600"
                >
                  {t('duplicates.deselectAll')}
                </button>
              </div>

              <button
                onClick={handleDelete}
                title={fullyTickedGroups.length > 0 ? t('duplicates.everyCopyTickedHint') : undefined}
                disabled={selectedCount === 0 || isDeleting || isRefreshing}
                className="flex items-center gap-2 px-4 py-1.5 bg-red-500 hover:bg-red-600 disabled:opacity-50 disabled:cursor-not-allowed text-white rounded text-sm"
              >
                {isDeleting ? (
                  <Loader2 size={14} className="animate-spin" />
                ) : (
                  <Trash2 size={14} />
                )}
                {t('duplicates.deleteSelected')} ({selectedCount})
              </button>
            </div>
          </>
        )}

        {/* Footer for scanning/empty/error states (close only) */}
        {(isScanning || error || groups.length === 0) && (
          <div className="flex justify-end px-4 py-3 border-t border-gray-200 dark:border-gray-700">
            <button
              onClick={onClose}
              className="px-3 py-1.5 text-sm text-gray-700 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 rounded"
            >
              {t('common.close')}
            </button>
          </div>
        )}
      </div>

      {/* Styled confirmation dialog (replaces window.confirm) */}
      {pendingDeleteConfirm && (
        <div className={`fixed inset-0 ${MODAL_Z.modalConfirm} bg-black/50 flex items-center justify-center`} role="dialog" aria-modal="true">
          <div className="bg-white dark:bg-gray-800 rounded-lg p-6 shadow-2xl max-w-sm animate-scale-in">
            <p className="text-gray-900 dark:text-gray-100 mb-4">
              {/* `deleteConfirm`, the key that exists. `duplicates.confirmDelete`
                  was in none of the 47 locales, so this line printed its own key
                  name at the user instead of a question (#537). */}
              {t('duplicates.deleteConfirm', { count: selectedCount })}
            </p>
            {fullyTickedGroups.length > 0 && (
              /* Named, not just counted: "3 groups" is not something a user can
                 check, and this is the one delete in this dialog that leaves no
                 copy behind. */
              <div className="mb-4 rounded border border-amber-300 bg-amber-50 p-3 text-xs text-amber-900 dark:border-amber-700 dark:bg-amber-900/30 dark:text-amber-200">
                <p className="mb-1 flex items-center gap-1.5 font-medium">
                  <AlertCircle size={13} className="shrink-0" />
                  {t('duplicates.everyCopyTicked')} ({fullyTickedGroups.length})
                </p>
                <ul className="list-disc pl-4">
                  {fullyTickedGroups.slice(0, 5).map((g) => (
                    <li key={g.files[0]} className="truncate">{getFileName(g.files[0])}</li>
                  ))}
                </ul>
                {fullyTickedGroups.length > 5 && (
                  <p className="mt-1 opacity-80">+{fullyTickedGroups.length - 5}</p>
                )}
              </div>
            )}
            <div className="flex justify-end gap-2">
              <button
                onClick={() => setPendingDeleteConfirm(false)}
                className="px-4 py-2 text-gray-600 dark:text-gray-400 hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg"
              >
                {t('common.cancel')}
              </button>
              <button
                onClick={runDelete}
                disabled={isDeleting || isRefreshing}
                className="px-4 py-2 text-white rounded-lg bg-red-500 hover:bg-red-600 disabled:opacity-50 disabled:cursor-not-allowed"
              >
                {t('common.delete')}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};

export default DuplicateFinderDialog;
