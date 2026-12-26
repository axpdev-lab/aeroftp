// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Trash2, RotateCcw, AlertTriangle, X, RefreshCw, Loader2, CheckSquare, Square } from 'lucide-react';
import { useTranslation } from '../i18n';
import { useDraggableModal } from '../hooks/useDraggableModal';
import { useModalFocusTrap } from '../hooks/useModalFocusTrap';
import { isLockScreenShown, useGuardedClose } from '../hooks/useGuardedClose';
import { GuardedCloseConfirm } from './GuardedCloseConfirm';
import { TrashTable, type TrashRow } from './Trash/TrashTable';
import { TrashError } from './Trash/TrashError';
import { TrashConfirmDialog } from './Trash/TrashConfirmDialog';
import { useHumanizedLog } from '../hooks/useHumanizedLog';
import { isTargetChangedRefusal } from '../utils/targetChanged';
import type { RemoteFile } from '../types';

/** How the backend's refusal of a folder whose own folder is still in the trash
 *  starts (`restore_error_text` in dosya.rs): nothing was sent to Dosya. */
const HOLDER_IN_TRASH_MARKER = 'PARENT_IN_TRASH:';
const isHolderInTrash = (err: unknown): boolean => String(err).startsWith(HOLDER_IN_TRASH_MARKER);

/** A command's error as shown: the backend's refusal once another connection
 *  holds the slot is said in words, and no marker is shown. */
function trashErrorText(err: unknown, t: (key: string) => string): string {
  return isTargetChangedRefusal(err) ? t('toast.remoteTargetChanged') : String(err).replace(`${HOLDER_IN_TRASH_MARKER} `, '');
}

/** The id and kind a Dosya trash command names an item by: a restored or
 *  purged folder takes everything under it. */
const trashTarget = (item: RemoteFile) => ({
  id: item.metadata?.id ?? '',
  isFolder: item.metadata?.kind === 'folder' || item.is_dir,
});

/** The key a row is selected by: its kind and Dosya id, never its path or
 *  name, which two trashed items share when they came from two folders or
 *  are two generations of one file. A row without an id keeps a key of its
 *  own, and the backend refuses a command for it. */
const trashKey = (item: RemoteFile, index: number) => {
  const { id, isFolder } = trashTarget(item);
  return id ? `${isFolder ? 'folder' : 'file'}:${id}` : `missing:${index}`;
};

/** The order to purge in: files first, then what was trashed first. The purge
 *  of a folder takes what was trashed from inside it before, and a command for
 *  such an item sent after that finds nothing. */
const purgeOrder = (a: RemoteFile, b: RemoteFile) => {
  const kind = Number(trashTarget(a).isFolder) - Number(trashTarget(b).isFolder);
  const [first, second] = [a.metadata?.deleted_at ?? '', b.metadata?.deleted_at ?? ''];
  return kind || (first < second ? -1 : first > second ? 1 : 0);
};

const normalizePath = (path: string): string => path.replace(/^\/+|\/+$/g, '');

const pathDepth = (path: string): number => {
  const norm = normalizePath(path);
  return norm ? norm.split('/').length : 0;
};

const isDescendantPath = (childPath: string, folderPath: string): boolean => {
  const child = normalizePath(childPath);
  const parent = normalizePath(folderPath);
  return parent !== '' && child.startsWith(`${parent}/`);
};

/** The order to restore in: folders before files, shallower path first, and on
 *  flat paths (same depth) most recently trashed first so an outer folder is
 *  restored before an inner folder trashed earlier. */
const restoreOrder = (a: RemoteFile, b: RemoteFile) => {
  const kind = Number(trashTarget(b).isFolder) - Number(trashTarget(a).isFolder);
  if (kind !== 0) return kind;
  const depth = pathDepth(a.path) - pathDepth(b.path);
  if (depth !== 0) return depth;
  const [first, second] = [a.metadata?.deleted_at ?? '', b.metadata?.deleted_at ?? ''];
  return second < first ? -1 : second > first ? 1 : 0;
};

interface DosyaTrashManagerProps {
  /** The backend connection generation the manager was opened on: every
   *  command carries it, and the backend refuses it once another connection
   *  holds the slot. */
  generation: number;
  onClose: () => void;
  onRefreshFiles?: () => void;
}

export function DosyaTrashManager({ generation, onClose, onRefreshFiles }: DosyaTrashManagerProps) {
  const t = useTranslation();
  const modalDrag = useDraggableModal();
  const panelRef = useRef<HTMLDivElement>(null);
  useModalFocusTrap(panelRef);
  const humanLog = useHumanizedLog();
  const [items, setItems] = useState<RemoteFile[]>([]);
  const [loading, setLoading] = useState(true);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Snapshots captured when a confirmation opens, and cleared whenever the
  // underlying selection or listing changes, so a yes never acts on unseen rows.
  const [pendingDeleteItems, setPendingDeleteItems] = useState<RemoteFile[] | null>(null);
  const [pendingEmptyItems, setPendingEmptyItems] = useState<RemoteFile[] | null>(null);
  useEffect(() => { setPendingDeleteItems(null); }, [selected, items]);
  useEffect(() => { setPendingEmptyItems(null); }, [items]);
  const confirming = pendingDeleteItems !== null || pendingEmptyItems !== null;
  // A restore or delete already sent goes on after a close: the backdrop is inert while it runs (Discussion #1527).
  // The hook takes Escape, so the app-wide shortcut leaves the panels behind alone.
  const guarded = useGuardedClose({ guard: actionLoading !== null ? 'busy' : null, onClose, escape: true, escapeSuspended: confirming });

  const loadTrash = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const result = await invoke<RemoteFile[]>('dosya_list_trash', { generation });
      setItems(result);
      setSelected(new Set());
    } catch (err) {
      setError(String(err));
    } finally {
      setLoading(false);
    }
  }, [generation]);

  useEffect(() => {
    loadTrash();
  }, [loadTrash]);

  // Escape dismisses the innermost surface: an open confirmation first, the
  // manager only when none is pending (Discussion #1527).
  useEffect(() => {
    if (!confirming) return;
    const handleKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.defaultPrevented || isLockScreenShown()) return;
      e.preventDefault();
      setPendingDeleteItems(null);
      setPendingEmptyItems(null);
    };
    window.addEventListener('keydown', handleKey);
    return () => window.removeEventListener('keydown', handleKey);
  }, [confirming]);

  const keyed = useMemo(() => items.map((item, index) => ({ key: trashKey(item, index), item })), [items]);

  const toggleSelectAll = () => {
    if (selected.size === items.length) {
      setSelected(new Set());
    } else {
      setSelected(new Set(keyed.map(k => k.key)));
    }
  };

  const getSelectedItems = (): RemoteFile[] => {
    return keyed.filter(k => selected.has(k.key)).map(k => k.item);
  };

  const handleRestore = async () => {
    const sel = getSelectedItems();
    if (sel.length === 0) return;
    const selectedCount = sel.length;
    const logId = humanLog.logRaw('activity.trash_restore_start', 'INFO', { provider: 'Dosya', count: selectedCount });
    setActionLoading('restore');
    setError(null);
    try {
      const ordered = [...sel].sort(restoreOrder);
      // What was not restored, for good, and why.
      const failed: RemoteFile[] = [];
      const reason = { first: null as string | null, connectionChanged: false };
      const isUnder = (item: RemoteFile, folders: RemoteFile[]): boolean => {
        const parentId = item.metadata?.parent_id || item.metadata?.folder_id;
        return folders.some(folder => trashTarget(folder).isFolder
          && ((!!parentId && trashTarget(folder).id === parentId) || isDescendantPath(item.path, folder.path)));
      };
      /** Send each item once. Returns the folders to try again, those whose
       *  own folder is still in the trash, and whether any item went back. */
      const attempt = async (batch: RemoteFile[]) => {
        const held: RemoteFile[] = [];
        let heldReason: string | null = null;
        let progress = false;
        for (const item of batch) {
          if (isUnder(item, failed)) { failed.push(item); continue; }
          if (isUnder(item, held)) { held.push(item); continue; }
          try {
            await invoke('dosya_restore_from_trash', { ...trashTarget(item), generation });
            progress = true;
          } catch (err) {
            if (isHolderInTrash(err)) {
              held.push(item);
              heldReason ??= String(err);
              continue;
            }
            failed.push(item);
            if (isTargetChangedRefusal(err)) {
              reason.first = String(err);
              reason.connectionChanged = true;
              break;
            }
            reason.first ??= String(err);
          }
        }
        return { held, heldReason, progress };
      };
      // Two folders trashed at the same moment may come inner first: the inner
      // one is tried again as long as a round restores something. No other
      // failure is, since its restore may have gone through.
      let round = await attempt(ordered.filter(item => trashTarget(item).isFolder));
      while (round.held.length > 0 && round.progress && !reason.connectionChanged) {
        round = await attempt(round.held);
      }
      failed.push(...round.held);
      reason.first ??= round.heldReason;
      // The files go last, so each is sent once, with its folder back.
      if (!reason.connectionChanged) {
        await attempt(ordered.filter(item => !trashTarget(item).isFolder));
      }
      const firstError = reason.first;
      const failedCount = failed.length;
      if (failedCount === 0) {
        humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_restore_success', { provider: 'Dosya', count: selectedCount }) });
        await loadTrash();
        onRefreshFiles?.();
      } else {
        const summary = firstError && isTargetChangedRefusal(firstError)
          ? firstError
          : failedCount > 1 && firstError
            ? `${t('aerofile.failedCount', { count: failedCount })}: ${firstError}`
            : (firstError ?? t('aerofile.failedCount', { count: failedCount }));
        humanLog.updateEntry(logId, {
          status: 'error',
          message: failedCount > 1
            ? `${t('activity.trash_restore_error', { provider: 'Dosya' })} (${t('aerofile.failedCount', { count: failedCount })})`
            : t('activity.trash_restore_error', { provider: 'Dosya' }),
        });
        await loadTrash();
        onRefreshFiles?.();
        setError(summary);
      }
    } finally {
      setActionLoading(null);
    }
  };

  /** Purge these items and no other: the backend goes through the ids given. */
  const purgeItems = (sel: RemoteFile[]) => invoke('dosya_empty_trash', {
    items: [...sel].sort(purgeOrder).map(item => ({ ...trashTarget(item), name: item.name })),
    generation,
  });

  const handlePermanentDelete = () => {
    if (loading) return;
    const sel = getSelectedItems();
    if (sel.length === 0) return;
    setPendingDeleteItems(sel);
  };

  const confirmPermanentDelete = async () => {
    const sel = pendingDeleteItems;
    setPendingDeleteItems(null);
    if (!sel || sel.length === 0) return;
    const selectedCount = sel.length;
    const logId = humanLog.logRaw('activity.trash_delete_start', 'INFO', { provider: 'Dosya', count: selectedCount });
    setActionLoading('delete');
    setError(null);
    try {
      // One command for all of them: a folder takes what was trashed from
      // inside it, and an item already gone with it does not stop the others.
      await purgeItems(sel);
      humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_delete_success', { provider: 'Dosya', count: selectedCount }) });
      await loadTrash();
      onRefreshFiles?.();
    } catch (err) {
      humanLog.updateEntry(logId, { status: 'error', message: t('activity.trash_delete_error', { provider: 'Dosya' }) });
      await loadTrash();
      onRefreshFiles?.();
      setError(String(err));
    } finally {
      setActionLoading(null);
    }
  };

  const handleEmptyTrash = () => {
    if (loading || items.length === 0) return;
    setPendingEmptyItems(items);
  };

  const confirmEmptyTrash = async () => {
    const snapshot = pendingEmptyItems;
    setPendingEmptyItems(null);
    if (!snapshot || snapshot.length === 0) return;
    const totalCount = snapshot.length;
    const logId = humanLog.logRaw('activity.trash_empty_start', 'INFO', { provider: 'Dosya', count: totalCount });
    setActionLoading('empty');
    setError(null);
    try {
      // The items captured when the confirmation opened, not a later listing:
      // what was trashed since the window was read was never shown, so it is not purged.
      await purgeItems(snapshot);
      humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_empty_success', { provider: 'Dosya' }) });
      await loadTrash();
      onRefreshFiles?.();
    } catch (err) {
      humanLog.updateEntry(logId, { status: 'error', message: t('activity.trash_empty_error', { provider: 'Dosya' }) });
      await loadTrash();
      onRefreshFiles?.();
      setError(String(err));
    } finally {
      setActionLoading(null);
    }
  };

  // Normalized for the shared trash table (sorting, Type column,
  // Ctrl/Shift and rubber-band selection live there).
  const trashRows: TrashRow[] = useMemo(
    () => keyed.map(({ key, item }) => ({
      id: key,
      name: item.name,
      isDir: item.is_dir,
      size: item.size,
      // The day it was trashed: two copies of one file share their own date.
      deletedAt: item.metadata?.deleted_at ?? null,
    })),
    [keyed],
  );

  return (
    <div className="fixed inset-0 z-[9999] flex items-center justify-center bg-black/50" onClick={guarded.onBackdropClick}>
      <div
        ref={panelRef}
        {...modalDrag.panelProps}
        className="bg-white dark:bg-gray-800 border border-gray-200 dark:border-gray-700 rounded-lg shadow-2xl w-[680px] max-h-[80vh] flex flex-col animate-scale-in"
        onClick={e => e.stopPropagation()}
        role="dialog"
        aria-modal="true"
        aria-label={t('contextMenu.dosyaTrashTitle')}
      >
        <div {...modalDrag.dragHandleProps} className="flex items-center justify-between px-4 py-3 border-b border-gray-200 dark:border-gray-700 cursor-grab active:cursor-grabbing">
          <div className="flex items-center gap-2">
            <Trash2 size={18} className="text-sky-500" />
            <h2 className="text-sm font-semibold text-gray-900 dark:text-gray-100">
              {t('contextMenu.dosyaTrashTitle')}
            </h2>
            <span className="text-xs text-gray-500 dark:text-gray-500">({items.length})</span>
          </div>
          <div className="flex items-center gap-1">
            <button
              onClick={loadTrash}
              disabled={loading}
              className="p-1.5 rounded hover:bg-gray-100 dark:hover:bg-gray-700 text-gray-600 dark:text-gray-400"
              title={t('common.refresh')}
            >
              <RefreshCw size={14} className={loading ? 'animate-spin' : ''} />
            </button>
            <button
              onClick={guarded.requestClose}
              className="p-1.5 rounded hover:bg-gray-100 dark:hover:bg-gray-700 text-gray-600 dark:text-gray-400"
            >
              <X size={14} />
            </button>
          </div>
        </div>

        {items.length > 0 && (
          <div className="flex items-center gap-2 px-4 py-2 border-b border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-800">
            <button
              onClick={toggleSelectAll}
              disabled={loading}
              className="flex items-center gap-1.5 px-2 py-1 text-xs rounded hover:bg-gray-100 dark:hover:bg-gray-700 text-gray-600 dark:text-gray-400 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {selected.size === items.length ? <CheckSquare size={12} /> : <Square size={12} />}
              {selected.size === items.length ? t('contextMenu.trashDeselectAll') : t('contextMenu.trashSelectAll')}
            </button>
            <div className="flex-1" />
            <button
              onClick={handleRestore}
              disabled={loading || selected.size === 0 || actionLoading !== null}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-sky-600 text-white hover:bg-sky-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'restore' ? <Loader2 size={12} className="animate-spin" /> : <RotateCcw size={12} />}
              {t('contextMenu.restoreFromTrash')} {selected.size > 0 && `(${selected.size})`}
            </button>
            <button
              onClick={handlePermanentDelete}
              disabled={loading || selected.size === 0 || actionLoading !== null}
              title={t(getSelectedItems().some(item => trashTarget(item).isFolder)
                ? 'contextMenu.trashFolderTakesEarlier' : 'contextMenu.permanentDeleteHint')}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-red-600 text-white hover:bg-red-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'delete' ? <Loader2 size={12} className="animate-spin" /> : <Trash2 size={12} />}
              {t('contextMenu.permanentDelete')}
            </button>
            <button
              onClick={handleEmptyTrash}
              disabled={loading || items.length === 0 || actionLoading !== null}
              title={t('contextMenu.emptyTrashHint')}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-amber-600 text-white hover:bg-amber-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'empty' ? <Loader2 size={12} className="animate-spin" /> : <AlertTriangle size={12} />}
              {t('contextMenu.emptyTrash')}
            </button>
          </div>
        )}

        <div className="flex-1 overflow-y-auto min-h-0">
          {error && items.length > 0 && !loading && <TrashError message={trashErrorText(error, t)} />}
          {loading ? (
            <div className="flex items-center justify-center py-12 text-gray-600 dark:text-gray-400">
              <Loader2 size={20} className="animate-spin mr-2" />
              {t('contextMenu.trashLoading')}
            </div>
          ) : error && items.length === 0 ? (
            <div className="flex items-center justify-center py-12 text-red-500">
              <AlertTriangle size={16} className="mr-2" />
              {trashErrorText(error, t)}
            </div>
          ) : items.length === 0 ? (
            <div className="flex flex-col items-center justify-center py-12 text-gray-500 dark:text-gray-500">
              <Trash2 size={32} className="mb-2 opacity-30" />
              {t('contextMenu.trashEmpty')}
            </div>
          ) : (
            <TrashTable
              rows={trashRows}
              selected={selected}
              setSelected={setSelected}
              rowTintClass="bg-sky-500/10"
              accentClass="text-sky-500"
            />
          )}
        </div>
      </div>

      {pendingDeleteItems && (
        <TrashConfirmDialog
          message={(
            <>
              <p>{t('contextMenu.permanentDeleteConfirm', { count: pendingDeleteItems.length })}</p>
              {pendingDeleteItems.some(item => trashTarget(item).isFolder) && (
                <p className="mt-2">{t('contextMenu.trashFolderTakesEarlier')}</p>
              )}
            </>
          )}
          confirmLabel={t('contextMenu.permanentDelete')}
          onCancel={() => setPendingDeleteItems(null)}
          onConfirm={confirmPermanentDelete}
        />
      )}
      {pendingEmptyItems && (
        <TrashConfirmDialog
          message={t('contextMenu.emptyTrashConfirm')}
          confirmLabel={t('contextMenu.emptyTrash')}
          onCancel={() => setPendingEmptyItems(null)}
          onConfirm={confirmEmptyTrash}
        />
      )}
      {guarded.confirmOpen && guarded.confirmKind && (
        <GuardedCloseConfirm kind={guarded.confirmKind} canAbort={guarded.canAbort} onKeep={guarded.cancelConfirm} onConfirm={guarded.confirmAndClose} />
      )}
    </div>
  );
}
