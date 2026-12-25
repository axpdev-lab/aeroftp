// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useState, useEffect, useCallback, useMemo } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Trash2, RotateCcw, AlertTriangle, X, RefreshCw, Loader2, CheckSquare, Square } from 'lucide-react';
import { useTranslation } from '../i18n';
import { useDraggableModal } from '../hooks/useDraggableModal';
import { isLockScreenShown, useGuardedClose } from '../hooks/useGuardedClose';
import { GuardedCloseConfirm } from './GuardedCloseConfirm';
import { TrashTable, type TrashRow } from './Trash/TrashTable';
import { TrashError } from './Trash/TrashError';
import { TrashConfirmDialog } from './Trash/TrashConfirmDialog';
import { useHumanizedLog } from '../hooks/useHumanizedLog';
import type { RemoteFile } from '../types';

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

interface DosyaTrashManagerProps {
  onClose: () => void;
  onRefreshFiles?: () => void;
}

export function DosyaTrashManager({ onClose, onRefreshFiles }: DosyaTrashManagerProps) {
  const t = useTranslation();
  const modalDrag = useDraggableModal();
  const humanLog = useHumanizedLog();
  const [items, setItems] = useState<RemoteFile[]>([]);
  const [loading, setLoading] = useState(true);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pendingDeleteConfirm, setPendingDeleteConfirm] = useState(false);
  // A confirmation is about the selection it opened on: a selection that
  // changes under it closes it, so a yes never acts on other rows.
  useEffect(() => { setPendingDeleteConfirm(false); }, [selected]);
  const [pendingEmptyConfirm, setPendingEmptyConfirm] = useState(false);
  const confirming = pendingDeleteConfirm || pendingEmptyConfirm;
  // A restore or delete already sent goes on after a close: the backdrop is inert while it runs (Discussion #1527).
  // The hook takes Escape, so the app-wide shortcut leaves the panels behind alone.
  const guarded = useGuardedClose({ guard: actionLoading !== null ? 'busy' : null, onClose, escape: true, escapeSuspended: confirming });

  const loadTrash = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const result = await invoke<RemoteFile[]>('dosya_list_trash');
      setItems(result);
      setSelected(new Set());
    } catch (err) {
      setError(String(err));
    } finally {
      setLoading(false);
    }
  }, []);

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
      setPendingDeleteConfirm(false);
      setPendingEmptyConfirm(false);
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
      for (const item of sel) {
        await invoke('dosya_restore_from_trash', trashTarget(item));
      }
      humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_restore_success', { provider: 'Dosya', count: selectedCount }) });
      await loadTrash();
      onRefreshFiles?.();
    } catch (err) {
      humanLog.updateEntry(logId, { status: 'error', message: t('activity.trash_restore_error', { provider: 'Dosya' }) });
      await loadTrash();
      onRefreshFiles?.();
      setError(String(err));
    } finally {
      setActionLoading(null);
    }
  };

  const handlePermanentDelete = () => {
    if (selected.size === 0) return;
    setPendingDeleteConfirm(true);
  };

  const confirmPermanentDelete = async () => {
    setPendingDeleteConfirm(false);
    const sel = getSelectedItems();
    if (sel.length === 0) return;
    const selectedCount = sel.length;
    const logId = humanLog.logRaw('activity.trash_delete_start', 'INFO', { provider: 'Dosya', count: selectedCount });
    setActionLoading('delete');
    setError(null);
    try {
      for (const item of [...sel].sort(purgeOrder)) {
        await invoke('dosya_permanently_delete_trash', trashTarget(item));
      }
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

  const confirmEmptyTrash = async () => {
    setPendingEmptyConfirm(false);
    const totalCount = items.length;
    const logId = humanLog.logRaw('activity.trash_empty_start', 'INFO', { provider: 'Dosya', count: totalCount });
    setActionLoading('empty');
    setError(null);
    try {
      // The items on screen, not a new listing: what was trashed since the
      // window was read was never shown, so it is not purged.
      await invoke('dosya_empty_trash', {
        items: [...items].sort(purgeOrder).map(item => ({ ...trashTarget(item), name: item.name })),
      });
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
              className="flex items-center gap-1.5 px-2 py-1 text-xs rounded hover:bg-gray-100 dark:hover:bg-gray-700 text-gray-600 dark:text-gray-400"
            >
              {selected.size === items.length ? <CheckSquare size={12} /> : <Square size={12} />}
              {selected.size === items.length ? t('contextMenu.trashDeselectAll') : t('contextMenu.trashSelectAll')}
            </button>
            <div className="flex-1" />
            <button
              onClick={handleRestore}
              disabled={selected.size === 0 || actionLoading !== null}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-sky-600 text-white hover:bg-sky-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'restore' ? <Loader2 size={12} className="animate-spin" /> : <RotateCcw size={12} />}
              {t('contextMenu.restoreFromTrash')} {selected.size > 0 && `(${selected.size})`}
            </button>
            <button
              onClick={handlePermanentDelete}
              disabled={selected.size === 0 || actionLoading !== null}
              title={t('contextMenu.permanentDeleteHint')}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-red-600 text-white hover:bg-red-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'delete' ? <Loader2 size={12} className="animate-spin" /> : <Trash2 size={12} />}
              {t('contextMenu.permanentDelete')}
            </button>
            <button
              onClick={() => setPendingEmptyConfirm(true)}
              disabled={items.length === 0 || actionLoading !== null}
              title={t('contextMenu.emptyTrashHint')}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-amber-600 text-white hover:bg-amber-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'empty' ? <Loader2 size={12} className="animate-spin" /> : <AlertTriangle size={12} />}
              {t('contextMenu.emptyTrash')}
            </button>
          </div>
        )}

        <div className="flex-1 overflow-y-auto min-h-0">
          {error && items.length > 0 && !loading && <TrashError message={error} />}
          {loading ? (
            <div className="flex items-center justify-center py-12 text-gray-600 dark:text-gray-400">
              <Loader2 size={20} className="animate-spin mr-2" />
              {t('contextMenu.trashLoading')}
            </div>
          ) : error && items.length === 0 ? (
            <div className="flex items-center justify-center py-12 text-red-500">
              <AlertTriangle size={16} className="mr-2" />
              {error}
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

      {pendingDeleteConfirm && (
        <TrashConfirmDialog
          message={t('contextMenu.permanentDeleteConfirm', { count: selected.size })}
          confirmLabel={t('contextMenu.permanentDelete')}
          onCancel={() => setPendingDeleteConfirm(false)}
          onConfirm={confirmPermanentDelete}
        />
      )}
      {pendingEmptyConfirm && (
        <TrashConfirmDialog
          message={t('contextMenu.emptyTrashConfirm')}
          confirmLabel={t('contextMenu.emptyTrash')}
          onCancel={() => setPendingEmptyConfirm(false)}
          onConfirm={confirmEmptyTrash}
        />
      )}
      {guarded.confirmOpen && guarded.confirmKind && (
        <GuardedCloseConfirm kind={guarded.confirmKind} canAbort={guarded.canAbort} onKeep={guarded.cancelConfirm} onConfirm={guarded.confirmAndClose} />
      )}
    </div>
  );
}
