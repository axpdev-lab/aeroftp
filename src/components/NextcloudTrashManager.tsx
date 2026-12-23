// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useState, useEffect, useCallback, useMemo } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Trash2, RotateCcw, AlertTriangle, X, RefreshCw, Loader2, Folder, File, CheckSquare, Square } from 'lucide-react';
import { useTranslation } from '../i18n';
import { useDraggableModal } from '../hooks/useDraggableModal';
import { useGuardedClose } from '../hooks/useGuardedClose';
import { GuardedCloseConfirm } from './GuardedCloseConfirm';
import { TrashTable, type TrashRow } from './Trash/TrashTable';
import { TrashError } from './Trash/TrashError';
import { TrashConfirmDialog } from './Trash/TrashConfirmDialog';
import { useHumanizedLog } from '../hooks/useHumanizedLog';
import { formatSize } from '../utils/formatters';
import { isTargetChangedRefusal } from '../utils/targetChanged';

interface NextcloudTrashItem {
  id: string;
  name: string;
  original_path: string;
  deleted_at: number;
  size: number;
  is_dir: boolean;
}

/** A command's error as shown: the backend's refusal once another connection
 *  holds the slot is said in words, not as its marker. */
function trashErrorText(err: unknown, t: (key: string) => string): string {
  return isTargetChangedRefusal(err) ? t('toast.remoteTargetChanged') : String(err);
}

interface NextcloudTrashManagerProps {
  /** The backend connection generation the manager was opened on: every
   *  command carries it, and the backend refuses it once another connection
   *  holds the slot. */
  generation: number;
  providerName?: string;
  onClose: () => void;
  onRefreshFiles?: () => void;
}

export function NextcloudTrashManager({ generation, providerName, onClose, onRefreshFiles }: NextcloudTrashManagerProps) {
  const t = useTranslation();
  const modalDrag = useDraggableModal();
  const humanLog = useHumanizedLog();
  // The preset's name (Murena Workspace, Felicloud, TAB.DIGITAL) in the title
  // and in every Activity Log line; a plain Nextcloud says Nextcloud.
  const label = providerName || 'Nextcloud';
  const [items, setItems] = useState<NextcloudTrashItem[]>([]);
  const [loading, setLoading] = useState(true);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  // A restore or delete already sent goes on after a close: the backdrop is inert while it runs (Discussion #1527).
  const guarded = useGuardedClose({ guard: actionLoading !== null ? 'busy' : null, onClose });

  const loadTrash = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const result = await invoke<NextcloudTrashItem[]>('webdav_list_trash', { generation });
      result.sort((a, b) => b.deleted_at - a.deleted_at);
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


  const toggleSelectAll = () => {
    if (selected.size === items.length) {
      setSelected(new Set());
    } else {
      setSelected(new Set(items.map(i => i.id)));
    }
  };

  const getSelectedIds = (): string[] => {
    return items.filter(i => selected.has(i.id)).map(i => i.id);
  };

  const handleRestore = async () => {
    const ids = getSelectedIds();
    if (ids.length === 0) return;
    const selectedCount = ids.length;
    const logId = humanLog.logRaw('activity.trash_restore_start', 'INFO', { provider: label, count: selectedCount });
    setActionLoading('restore');
    try {
      await invoke('webdav_restore_trash', { ids, generation });
      humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_restore_success', { provider: label, count: selectedCount }) });
      await loadTrash();
      onRefreshFiles?.();
    } catch (err) {
      humanLog.updateEntry(logId, { status: 'error', message: t('activity.trash_restore_error', { provider: label }) });
      await loadTrash();
      onRefreshFiles?.();
      setError(String(err));
    } finally {
      setActionLoading(null);
    }
  };

  const [pendingDeleteConfirm, setPendingDeleteConfirm] = useState(false);
  // A confirmation is about the selection it opened on: a selection that
  // changes under it closes it, so a yes never acts on other rows.
  useEffect(() => { setPendingDeleteConfirm(false); }, [selected]);
  const [pendingEmptyConfirm, setPendingEmptyConfirm] = useState(false);

  const handleDeleteSelected = () => {
    if (selected.size === 0) return;
    setPendingDeleteConfirm(true);
  };

  const confirmPermanentDelete = async () => {
    setPendingDeleteConfirm(false);
    const ids = getSelectedIds();
    if (ids.length === 0) return;
    const selectedCount = ids.length;
    const logId = humanLog.logRaw('activity.trash_delete_start', 'INFO', { provider: label, count: selectedCount });
    setActionLoading('delete');
    try {
      await invoke('webdav_delete_trash', { ids, generation });
      humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_delete_success', { provider: label, count: selectedCount }) });
      await loadTrash();
    } catch (err) {
      humanLog.updateEntry(logId, { status: 'error', message: t('activity.trash_delete_error', { provider: label }) });
      await loadTrash();
      setError(String(err));
    } finally {
      setActionLoading(null);
    }
  };

  const handleEmptyTrash = () => {
    if (items.length === 0) return;
    setPendingEmptyConfirm(true);
  };

  const confirmEmptyTrash = async () => {
    setPendingEmptyConfirm(false);
    const totalCount = items.length;
    const logId = humanLog.logRaw('activity.trash_empty_start', 'INFO', { provider: label, count: totalCount });
    setActionLoading('empty');
    try {
      await invoke('webdav_empty_trash', { generation });
      humanLog.updateEntry(logId, { status: 'success', message: t('activity.trash_empty_success', { provider: label }) });
      await loadTrash();
      onRefreshFiles?.();
    } catch (err) {
      humanLog.updateEntry(logId, { status: 'error', message: t('activity.trash_empty_error', { provider: label }) });
      await loadTrash();
      onRefreshFiles?.();
      setError(String(err));
    } finally {
      setActionLoading(null);
    }
  };

  const formatDeletedDate = (timestamp: number): string => {
    if (timestamp === 0) return '\u2014';
    const date = new Date(timestamp * 1000);
    return date.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
  };

  // Escape dismisses the innermost surface: an open confirmation first, the
  // manager only when none is pending (Discussion #1527).
  useEffect(() => {
    const handleKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return;
      if (pendingDeleteConfirm) { setPendingDeleteConfirm(false); return; }
      if (pendingEmptyConfirm) { setPendingEmptyConfirm(false); return; }
      guarded.requestClose();
    };
    window.addEventListener('keydown', handleKey);
    return () => window.removeEventListener('keydown', handleKey);
  }, [guarded.requestClose, pendingDeleteConfirm, pendingEmptyConfirm]);


  // Normalized for the shared trash table (sorting, Type column,
  // Ctrl/Shift and rubber-band selection live there).
  const trashRows: TrashRow[] = useMemo(
    () => items.map(item => ({
      id: item.id,
      name: item.name,
      isDir: item.is_dir,
      size: item.size,
      // formatDeletedDate reads 0 as unknown and prints an em dash, so the sort
      // key has to agree: as a number, 0 would be 1970 and would sort ahead of
      // every real date instead of landing in the unknown group.
      deletedAtMs: item.deleted_at ? item.deleted_at * 1000 : null,
      deletedAtLabel: formatDeletedDate(item.deleted_at),
    })),
    [items],
  );

  // Nextcloud is the one provider that reports where the item used to live, and
  // that column survives the move to the shared table as an extra column.
  const originalPathById = useMemo(
    () => new Map(items.map(item => [item.id, item.original_path])),
    [items],
  );
  const originalPathColumn = useMemo(
    () => [{
      key: 'originalPath',
      header: t('contextMenu.trashOriginalPath'),
      className: 'truncate max-w-[160px]',
      render: (row: TrashRow) => {
        const path = originalPathById.get(row.id) || '/';
        return <span title={path}>{path}</span>;
      },
    }],
    [originalPathById, t],
  );

  return (
    <div className="fixed inset-0 z-[9999] flex items-center justify-center bg-black/50" onClick={guarded.onBackdropClick}>
      <div
        {...modalDrag.panelProps}
        className="bg-white dark:bg-gray-800 border border-gray-200 dark:border-gray-700 rounded-lg shadow-2xl w-[640px] max-h-[80vh] flex flex-col animate-scale-in"
        onClick={e => e.stopPropagation()}
        role="dialog"
        aria-modal="true"
        aria-label={t('contextMenu.trashTitle')}
      >
        {/* Header */}
        <div {...modalDrag.dragHandleProps} className="flex items-center justify-between px-4 py-3 border-b border-gray-200 dark:border-gray-700 cursor-grab active:cursor-grabbing">
          <div className="flex items-center gap-2">
            <Trash2 size={18} className="text-orange-500" />
            <h2 className="text-sm font-semibold text-gray-900 dark:text-gray-100">
              {t('contextMenu.trashTitle')} - {label}
            </h2>
            <span className="text-xs text-gray-500 dark:text-gray-500">
              ({items.length})
            </span>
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

        {/* Toolbar */}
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
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-blue-600 text-white hover:bg-blue-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'restore' ? <Loader2 size={12} className="animate-spin" /> : <RotateCcw size={12} />}
              {t('contextMenu.restoreFromTrash')} {selected.size > 0 && `(${selected.size})`}
            </button>
            <button
              onClick={handleDeleteSelected}
              disabled={selected.size === 0 || actionLoading !== null}
              title={t('contextMenu.permanentDeleteHint')}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-orange-600 text-white hover:bg-orange-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'delete' ? <Loader2 size={12} className="animate-spin" /> : <Trash2 size={12} />}
              {t('contextMenu.permanentDelete')} {selected.size > 0 && `(${selected.size})`}
            </button>
            <button
              onClick={handleEmptyTrash}
              disabled={actionLoading !== null}
              title={t('contextMenu.emptyTrashHint')}
              className="flex items-center gap-1.5 px-3 py-1 text-xs rounded bg-red-600 text-white hover:bg-red-700 disabled:opacity-40 disabled:cursor-not-allowed"
            >
              {actionLoading === 'empty' ? <Loader2 size={12} className="animate-spin" /> : <AlertTriangle size={12} />}
              {t('contextMenu.emptyTrash')}
            </button>
          </div>
        )}

        {/* Content */}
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
              rowTintClass="bg-blue-500/10"
              accentClass="text-blue-500"
              extraColumns={originalPathColumn}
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
