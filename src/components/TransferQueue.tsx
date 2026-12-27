// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { TID } from '../utils/testIds';
import * as React from 'react';
import { useState, useEffect, useRef, useCallback, useMemo } from 'react';
import { Upload, Download, Check, X, Clock, Loader2, Folder, RotateCcw, Trash2, Copy, Square, ChevronDown, Zap, AlertTriangle, Play, Minus, Plus } from 'lucide-react';
import { formatBytes, formatClock, formatSpeed } from '../utils/formatters';
import { useLiveSpeed } from '../utils/liveSpeed';
import { useTranslation } from '../i18n';
import { TransferProgressBar } from './TransferProgressBar';
import type { BatchProgressSnapshot } from '../hooks/useTransferEvents';
import {
    addItem as addItemHelper,
    addItems as addItemsHelper,
    applyItemProgress,
    clearRestoredFlags as clearRestoredFlagsHelper,
    isInterruptibleTransfer,
    listRestoredPendingIds,
    removeRestoredPending as removeRestoredPendingHelper,
    reorder as reorderHelper,
    startAll as startAllHelper,
    startStaged as startStagedHelper,
    computeFooterPercentage,
    queueDisplayCounts,
    queueElapsedSpan,
    dropRows,
    updateTransferStatus,
    cancelTransfer as cancelTransferHelper,
    stopItems as stopItemsHelper,
    retriedByRetryAll,
    retryAllFailed as retryAllFailedHelper,
    type AddItemOptions,
    type NewQueueItem,
} from './transferQueueActions';
import { copyText } from '../utils/clipboard';
import { sanitizeTransferErrorText } from '../utils/transferErrorClassifier';

// `staged` was added by TQ-3 (APPENDIX-TRANSFER-QUEUE). It represents an
// entry that was added to the queue without launching: the user can prune,
// reorder, then press Start (or Start all) to promote it to `pending`.
// The legacy "add and run" flow (auto-start mode) continues to bypass
// `staged` and adds entries directly as `pending`, byte-identical to today.
export type TransferStatus = 'staged' | 'pending' | 'transferring' | 'completed' | 'error';
export type TransferType = 'upload' | 'download';

export interface TransferItem {
    id: string;
    filename: string;
    path: string;
    size: number;
    status: TransferStatus;
    type: TransferType;
    progress?: number;
    /** Live transfer speed in bytes/sec for the active file (per-item, real). */
    speedBps?: number;
    error?: string;
    /**
     * The user stopped this row. Every decision reads this flag ("Retry all
     * failed", the journal status); `error` then only holds the label shown,
     * in the user's language, and no code reads it back.
     */
    cancelled?: boolean;
    startTime?: number;
    /** When its group began, once rows of that group left the list. */
    groupStart?: number;
    endTime?: number;
    /** Registered upfront from an AeroSync plan, not discovered file by file. */
    isPlannedSync?: boolean;
    // For folder transfers
    isFolder?: boolean;
    totalFiles?: number;
    completedFiles?: number;
    /**
     * TQ-7b: item was reloaded from the transfer-queue journal after restart.
     * Not auto-started; user reconnects and retries to re-run via the normal path.
     */
    restored?: boolean;
    /**
     * The account that queued it: no other sees it or starts it. `null`
     * without accounts, `undefined` until the first one is known.
     */
    account?: number | null;
}

interface TransferQueueProps {
    items: TransferItem[];
    onClear?: () => void;
    onClearCompleted?: () => void;
    onStopAll?: () => void;
    onRemoveItem?: (id: string) => void;
    onRetryItem?: (id: string) => void;
    /** Whether the row has an action to repeat: without one, no Retry is offered. */
    canRetryItem: (id: string) => boolean;
    onStartItem?: (id: string) => void;
    onStartAll?: () => void;
    isVisible: boolean;
    onToggle: () => void;
    forceStopMode?: boolean;
    isPaused?: boolean;
    pauseReason?: string | null;
    onResume?: () => void;
    onRetryAllFailed?: () => void;
    /** Real aggregate byte snapshot for the active folder/batch transfer (#364),
     *  so the footer bar climbs on real bytes instead of a lazily-enqueued
     *  item-count wave that pegs near 100% mid-batch. */
    activeBatchSnapshot?: BatchProgressSnapshot | null;
    /**
     * TQ-7c: startup banner actions when items were restored from the journal.
     * Resume all re-fires each restored item's retry callback; Discard drops them.
     */
    onResumeRestored?: () => void;
    onDiscardRestored?: () => void;
}

const StatusIcon: React.FC<{ status: TransferStatus }> = ({ status }) => {
    switch (status) {
        case 'staged':
            return <Play size={12} className="text-amber-500" />;
        case 'pending':
            return <Clock size={12} className="text-gray-400" />;
        case 'transferring':
            return <Loader2 size={12} className="text-cyan-400 animate-spin" />;
        case 'completed':
            return <Check size={12} className="text-green-400" />;
        case 'error':
            return <X size={12} className="text-red-400" />;
    }
};

const formatTime = (ms: number): string => {
    if (ms < 1000) return `${ms}ms`;
    if (ms < 60000) return `${(ms / 1000).toFixed(1)}s`;
    return `${Math.floor(ms / 60000)}m ${Math.floor((ms % 60000) / 1000)}s`;
};

/** Time since the current group of transfers began, as hh:mm:ss. Its own
 *  component, so the tick redraws one line and not the whole list. It stops at
 *  the last row's end, and rows still staged or restored do not start it. */
export const QueueElapsed: React.FC<{ items: ReadonlyArray<TransferItem> }> = ({ items }) => {
    const { startedAt, endedAt } = useMemo(() => queueElapsedSpan(items), [items]);
    const running = startedAt !== null && endedAt === null;
    const [now, setNow] = useState(() => Date.now());
    useEffect(() => {
        if (!running) return;
        setNow(Date.now());
        const clock = setInterval(() => setNow(Date.now()), 1000);
        return () => clearInterval(clock);
    }, [running, startedAt]);
    if (startedAt === null) return null;
    return <span className="tabular-nums" data-testid="queue-elapsed">{formatClock((endedAt ?? now) - startedAt)}</span>;
};

// ============ Context Menu for Queue Items ============
interface QueueContextMenuProps {
    x: number;
    y: number;
    item: TransferItem;
    onRetry?: (id: string) => void;
    onRemove?: (id: string) => void;
    onStart?: (id: string) => void;
    onClose: () => void;
}

const QueueContextMenu: React.FC<QueueContextMenuProps> = ({ x, y, item, onRetry, onRemove, onStart, onClose }) => {
    const t = useTranslation();
    const menuRef = useRef<HTMLDivElement>(null);

    useEffect(() => {
        const handleClick = (e: MouseEvent) => {
            if (menuRef.current && !menuRef.current.contains(e.target as Node)) onClose();
        };
        const handleKey = (e: KeyboardEvent) => { if (e.key === 'Escape') onClose(); };
        document.addEventListener('mousedown', handleClick);
        document.addEventListener('keydown', handleKey);
        return () => { document.removeEventListener('mousedown', handleClick); document.removeEventListener('keydown', handleKey); };
    }, [onClose]);

    // Adjust position to stay within viewport
    const adjustedX = Math.min(x, window.innerWidth - 200);
    const adjustedY = Math.min(y, window.innerHeight - 150);

    const menuItem = (icon: React.ReactNode, label: string, onClick: () => void, className = 'text-gray-700 dark:text-gray-300 hover:bg-gray-200 dark:hover:bg-gray-700') => (
        <button
            className={`flex items-center gap-2 w-full px-3 py-1.5 text-xs ${className} transition-colors`}
            onClick={() => { onClick(); onClose(); }}
        >
            {icon}{label}
        </button>
    );

    const copyItemDetails = () => {
        const dir = item.type === 'upload' ? 'UPLOAD' : 'DOWNLOAD';
        const st = item.status.toUpperCase();
        const sz = item.size > 0 ? formatBytes(item.size) : '0 B';
        const time = item.startTime && item.endTime ? ` ${((item.endTime - item.startTime) / 1000).toFixed(1)}s` : '';
        const err = item.error ? ` [${item.error}]` : '';
        const path = item.path ? ` (${item.path})` : '';
        void copyText(`${dir} ${st} ${item.filename}${path} ${sz}${time}${err}`).catch(() => undefined);
    };

    return (
        <div
            ref={menuRef}
            className="fixed z-[200] bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg shadow-xl py-1 min-w-[160px]"
            style={{ left: adjustedX, top: adjustedY }}
        >
            {menuItem(<Copy size={12} />, t('transfer.copy'), copyItemDetails)}
            {item.status === 'staged' && onStart && (
                menuItem(<Play size={12} />, t('transfer.start'), () => onStart(item.id))
            )}
            {(item.status === 'error' || (item.restored && item.status === 'pending')) && onRetry && (
                menuItem(<RotateCcw size={12} />, t('transfer.retry'), () => onRetry(item.id))
            )}
            {item.status === 'error' && item.error && (
                menuItem(<Copy size={12} />, t('transfer.copyError'), () => {
                    void copyText(item.error || '').catch(() => undefined);
                })
            )}
            {onRemove && item.status !== 'transferring' && (
                menuItem(<Trash2 size={12} />, t('transfer.remove'), () => onRemove(item.id), 'text-gray-700 dark:text-gray-300 hover:bg-red-100 dark:hover:bg-red-900/40 hover:text-red-600 dark:hover:text-red-300')
            )}
        </div>
    );
};

// ============ Header Dropdown Menu ============
interface HeaderDropdownProps {
    onClear?: () => void;
    onClearCompleted?: () => void;
    onStopAll?: () => void;
    onStartAll?: () => void;
    onRetryAllFailed?: () => void;
    hasCompleted: boolean;
    hasPending: boolean;
    hasItems: boolean;
    hasRetryable: boolean;
    hasStaged: boolean;
}

const HeaderDropdown: React.FC<HeaderDropdownProps> = ({ onClear, onClearCompleted, onStopAll, onStartAll, onRetryAllFailed, hasCompleted, hasPending, hasItems, hasRetryable, hasStaged }) => {
    const t = useTranslation();
    const [isOpen, setIsOpen] = useState(false);
    const buttonRef = useRef<HTMLButtonElement>(null);
    const dropdownRef = useRef<HTMLDivElement>(null);
    const [pos, setPos] = useState({ top: 0, right: 0 });

    useEffect(() => {
        if (!isOpen) return;
        const handleClick = (e: MouseEvent) => {
            if (dropdownRef.current && !dropdownRef.current.contains(e.target as Node) &&
                buttonRef.current && !buttonRef.current.contains(e.target as Node)) setIsOpen(false);
        };
        document.addEventListener('mousedown', handleClick);
        return () => document.removeEventListener('mousedown', handleClick);
    }, [isOpen]);

    const handleToggle = (e: React.MouseEvent) => {
        e.stopPropagation();
        if (!isOpen && buttonRef.current) {
            const rect = buttonRef.current.getBoundingClientRect();
            setPos({ top: rect.bottom + 4, right: window.innerWidth - rect.right });
        }
        setIsOpen(!isOpen);
    };

    const menuItem = (icon: React.ReactNode, label: string, onClick: () => void, disabled: boolean, className = '') => (
        <button
            className={`flex items-center gap-2 w-full px-3 py-1.5 text-xs transition-colors ${disabled ? 'text-gray-400 dark:text-gray-600 cursor-not-allowed' : `text-gray-700 dark:text-gray-300 hover:bg-gray-200 dark:hover:bg-gray-700 ${className}`}`}
            onClick={() => { if (!disabled) { onClick(); setIsOpen(false); } }}
            disabled={disabled}
        >
            {icon}{label}
        </button>
    );

    return (
        <>
            {/* #364: unlabelled, it sat where the other transfer window keeps its
                Minimize and was read as one. It is the actions menu; say so. */}
            <button
                ref={buttonRef}
                onClick={handleToggle}
                className="text-gray-400 dark:text-gray-500 hover:text-gray-700 dark:hover:text-gray-300 transition-colors flex items-center gap-0.5"
                title={t('transfer.moreActions')}
                aria-label={t('transfer.moreActions')}
                aria-expanded={isOpen}
            >
                <ChevronDown size={14} />
            </button>
            {isOpen && (
                <div ref={dropdownRef} className="fixed bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg shadow-xl py-1 min-w-[170px] z-[200]"
                    style={{ top: pos.top, right: pos.right }}
                >
                    {onStartAll && menuItem(<Play size={12} />, t('transfer.startAll'), onStartAll, !hasStaged)}
                    {onRetryAllFailed && menuItem(<RotateCcw size={12} />, t('transfer.retryAllFailed'), onRetryAllFailed, !hasRetryable)}
                    {onClearCompleted && menuItem(<Check size={12} />, t('transfer.clearCompleted'), onClearCompleted, !hasCompleted)}
                    {onStopAll && menuItem(<Square size={12} />, t('transfer.stopAllPending'), onStopAll, !hasPending)}
                    {onClear && menuItem(<Trash2 size={12} />, t('transfer.clearAll'), onClear, !hasItems, 'hover:text-red-300')}
                </div>
            )}
        </>
    );
};

// ============ Memoized Queue Row ============
// Extracted and memoized so a per-tick progress update (setItems re-creating
// the items array) re-renders ONLY the row whose item object actually changed:
// unchanged items keep their reference through setItems' map, so React.memo
// skips them instead of reconciling all (up to 200) rows every tick. The action
// callbacks are intentionally excluded from the comparator: every queue
// mutation uses a functional setState, so a stale callback identity still
// operates on the latest state. `t` is useCallback-memoized on the language, so
// it only changes identity on a language switch, which then re-renders the rows.
interface QueueItemRowProps {
    item: TransferItem;
    realIndex: number;
    t: ReturnType<typeof useTranslation>;
    onContextMenu: (e: React.MouseEvent, item: TransferItem) => void;
    onStartItem?: (id: string) => void;
    onRetryItem?: (id: string) => void;
    onRemoveItem?: (id: string) => void;
}

const QueueItemRow = React.memo<QueueItemRowProps>(({
    item, realIndex, t, onContextMenu, onStartItem, onRetryItem, onRemoveItem,
}) => {
    // The row's speed falls while the file's frames stop (a stalled server sends none).
    const live = useLiveSpeed(item.speedBps, `${item.progress}|${item.speedBps}`, item.status === 'transferring');
    return (
        <div
            data-testid={TID.queueItem}
            data-transfer-id={item.id}
            data-direction={item.type}
            data-status={item.status}
            className={`group flex items-center gap-2 px-2 py-1 rounded transition-all duration-300 ${item.status === 'transferring'
                ? 'bg-cyan-900/20 border-l-2 border-cyan-400'
                : item.status === 'error'
                    ? 'bg-red-900/20'
                    : item.status === 'completed'
                        ? 'text-gray-500'
                        : 'text-gray-500 dark:text-gray-400'
                }`}
            style={{
                animation: item.status === 'transferring' ? 'pulse 2s infinite' : 'none'
            }}
            onContextMenu={(e) => onContextMenu(e, item)}
        >
            {/* Line Number */}
            <span className="text-gray-400 dark:text-gray-600 w-6 text-right shrink-0">
                {String(realIndex + 1).padStart(3, '0')}
            </span>

            {/* Type Icon */}
            {item.isFolder
                ? <Folder size={10} className={item.type === 'upload' ? 'text-cyan-500 shrink-0' : 'text-orange-500 shrink-0'} />
                : item.type === 'upload'
                    ? <Upload size={10} className="text-cyan-500 shrink-0" />
                    : <Download size={10} className="text-orange-500 shrink-0" />
            }

            {/* Status Icon */}
            <StatusIcon status={item.status} />

            {/* Filename: truncate from start to always show extension */}
            <span className={`flex-1 overflow-hidden ${item.status === 'completed' ? 'text-gray-400 dark:text-gray-500' : 'text-gray-700 dark:text-gray-300'}`}
                title={item.restored ? `${item.filename} - ${t('transfer.restoredHint')}` : item.filename}
            >
                <span className="block" style={{ direction: 'rtl', textAlign: 'left', textOverflow: 'ellipsis', overflow: 'hidden', whiteSpace: 'nowrap' }}>
                    <bdi>{item.filename}</bdi>
                </span>
            </span>

            {/* TQ-7b: restored-from-previous-session badge */}
            {item.restored && item.status === 'pending' && (
                <span
                    className="px-1.5 py-0.5 rounded text-[10px] font-medium shrink-0 bg-amber-100 dark:bg-amber-900/40 text-amber-700 dark:text-amber-300"
                    title={t('transfer.restoredHint')}
                >
                    {t('transfer.restored')}
                </span>
            )}

            {/* Folder file count badge */}
            {item.isFolder && item.totalFiles !== undefined && item.totalFiles > 0 && (
                <span className={`px-1.5 py-0.5 rounded text-[10px] font-medium shrink-0 ${item.status === 'completed'
                    ? 'bg-green-900/50 text-green-400'
                    : item.status === 'transferring'
                        ? 'bg-cyan-900/50 text-cyan-400'
                        : 'bg-gray-200 dark:bg-gray-700 text-gray-500 dark:text-gray-400'
                    }`}>
                    {item.completedFiles || 0}/{item.totalFiles}
                </span>
            )}

            {/* Size */}
            <span className="text-gray-400 dark:text-gray-600 shrink-0">
                {formatBytes(item.size)}
            </span>

            {/* Per-file live speed (real, only while transferring) */}
            {item.status === 'transferring' && item.speedBps !== undefined && item.speedBps > 0 && (
                <span className="w-16 text-right tabular-nums text-cyan-600 dark:text-cyan-400 shrink-0 hidden sm:inline">
                    {formatSpeed(live.bps)}
                </span>
            )}

            {/* Progress bar (transferring) or Time/Error (else) */}
            {item.status === 'transferring' && item.progress !== undefined ? (
                <span className="w-28 flex items-center gap-1.5 shrink-0">
                    <span className="flex-1 min-w-0">
                        <TransferProgressBar percentage={item.progress} size="sm" />
                    </span>
                    <span className="w-9 text-right tabular-nums text-gray-500 dark:text-gray-400">{item.progress}%</span>
                </span>
            ) : (
                <span className={`w-14 text-right shrink-0 ${item.status === 'error' ? 'text-red-500 dark:text-red-400 cursor-help' : 'text-gray-500'}`}
                    title={item.status === 'error' && item.error ? item.error : undefined}
                >
                    {item.status === 'completed' && item.startTime && item.endTime
                        ? formatTime(item.endTime - item.startTime)
                        : item.status === 'error'
                            ? t('transfer.fail')
                            : '-'}
                </span>
            )}

            {/* Inline action buttons: hover only */}
            <span className="hidden group-hover:flex items-center gap-1 shrink-0 ml-1">
                <button
                    onClick={(e) => {
                        e.stopPropagation();
                        const dir = item.type === 'upload' ? 'UPLOAD' : 'DOWNLOAD';
                        const st = item.status.toUpperCase();
                        const sz = item.size > 0 ? formatBytes(item.size) : '0 B';
                        const time = item.startTime && item.endTime ? ` ${((item.endTime - item.startTime) / 1000).toFixed(1)}s` : '';
                        const err = item.error ? ` [${item.error}]` : '';
                        void copyText(`${dir} ${st} ${item.filename} ${sz}${time}${err}`).catch(() => undefined);
                    }}
                    className="p-0.5 text-gray-400 dark:text-gray-600 hover:text-blue-500 dark:hover:text-blue-400 transition-colors"
                    title={t('transfer.copy')}
                >
                    <Copy size={10} />
                </button>
                {item.status === 'staged' && onStartItem && (
                    <button
                        onClick={(e) => { e.stopPropagation(); onStartItem(item.id); }}
                        className="p-0.5 text-amber-500 hover:text-amber-400 transition-colors"
                        title={t('transfer.start')}
                    >
                        <Play size={10} />
                    </button>
                )}
                {(item.status === 'error' || (item.restored && item.status === 'pending')) && onRetryItem && (
                    <button
                        onClick={(e) => { e.stopPropagation(); onRetryItem(item.id); }}
                        className="p-0.5 text-gray-400 dark:text-gray-600 hover:text-cyan-500 dark:hover:text-cyan-400 transition-colors"
                        title={t('transfer.retry')}
                    >
                        <RotateCcw size={10} />
                    </button>
                )}
                {item.status !== 'transferring' && onRemoveItem && (
                    <button
                        onClick={(e) => { e.stopPropagation(); onRemoveItem(item.id); }}
                        className="p-0.5 text-gray-400 dark:text-gray-600 hover:text-red-500 dark:hover:text-red-400 transition-colors"
                        title={t('transfer.remove')}
                    >
                        <X size={10} />
                    </button>
                )}
            </span>
        </div>
    );
}, (prev, next) =>
    prev.item === next.item
    && prev.realIndex === next.realIndex
    && prev.t === next.t
);
QueueItemRow.displayName = 'QueueItemRow';

// ============ Main TransferQueue Component ============
export const TransferQueue: React.FC<TransferQueueProps> = ({
    items,
    onClear,
    onClearCompleted,
    onStopAll,
    onRemoveItem,
    onRetryItem,
    canRetryItem,
    onStartItem,
    onStartAll,
    isVisible,
    onToggle,
    forceStopMode,
    isPaused,
    pauseReason,
    onResume,
    onRetryAllFailed,
    activeBatchSnapshot,
    onResumeRestored,
    onDiscardRestored,
}) => {
    const t = useTranslation();
    const scrollRef = useRef<HTMLDivElement>(null);
    const [autoScroll, setAutoScroll] = useState(true);
    const [contextMenu, setContextMenu] = useState<{ x: number; y: number; item: TransferItem } | null>(null);
    // #364: this panel had no minimize of its own. Clicking its header hid it
    // outright, and the only way back was the status-bar tab, while the progress
    // card on the other side of the screen collapsed in place from a button in
    // its top-right corner. Both windows now minimize the same way: a Minimize
    // button in the top-right corner, and the header itself collapses to its
    // title row rather than vanishing.
    // Collapsed keeps the title row, so the counters and the live/staged badges
    // stay readable; it is the user's choice and nothing re-expands behind them.
    const [isCollapsed, setIsCollapsed] = useState(false);

    // Auto-scroll to bottom when new items added
    useEffect(() => {
        if (autoScroll && scrollRef.current) {
            scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
        }
    }, [items, autoScroll]);

    const handleScroll = () => {
        if (scrollRef.current) {
            const { scrollTop, scrollHeight, clientHeight } = scrollRef.current;
            setAutoScroll(scrollTop + clientHeight >= scrollHeight - 20);
        }
    };

    const handleContextMenu = useCallback((e: React.MouseEvent, item: TransferItem) => {
        e.preventDefault();
        e.stopPropagation();
        setContextMenu({ x: e.clientX, y: e.clientY, item });
    }, []);

    // Single-pass counting instead of 6 separate .filter() calls: O(n) vs O(6n)
    const { completedCount, errorCount, transferringCount, pendingCount, stagedCount, restoredPendingCount, primaryType, transferringProgressSum } = useMemo(() => {
        let completed = 0, error = 0, transferring = 0, pending = 0, staged = 0, restoredPending = 0, uploads = 0, progressSum = 0;
        for (const item of items) {
            if (item.status === 'completed') completed++;
            else if (item.status === 'error') error++;
            else if (item.status === 'transferring') { transferring++; progressSum += Math.max(0, Math.min(100, item.progress ?? 0)) / 100; }
            else if (item.status === 'pending') {
                pending++;
                if (item.restored) restoredPending++;
            }
            else if (item.status === 'staged') staged++;
            if (item.type === 'upload') uploads++;
        }
        return {
            completedCount: completed,
            errorCount: error,
            transferringCount: transferring,
            pendingCount: pending,
            stagedCount: staged,
            restoredPendingCount: restoredPending,
            transferringProgressSum: progressSum,
            primaryType: (uploads >= items.length - uploads ? 'upload' : 'download') as TransferType
        };
    }, [items]);

    // Wave-scoped aggregate: the footer bar reflects the CURRENT transfer wave,
    // not the lifetime queue (owner: "l'avanzamento tiene conto di tutta la
    // queue"). Capture the finished count at each idle->active transition, so a
    // new wave starts the bar from 0 instead of inheriting old completed items,
    // and a finished wave stays at 100% (the baseline is not bumped on completion).
    const finishedCount = completedCount + errorCount;
    const activeCount = transferringCount + pendingCount + stagedCount;
    const waveBaselineRef = useRef(0);
    const prevActiveRef = useRef(0);
    useEffect(() => {
        if (items.length === 0) { waveBaselineRef.current = 0; prevActiveRef.current = 0; return; }
        if (prevActiveRef.current === 0 && activeCount > 0) {
            waveBaselineRef.current = finishedCount;
        }
        prevActiveRef.current = activeCount;
    }, [items.length, activeCount, finishedCount]);
    const waveBaseline = Math.min(waveBaselineRef.current, finishedCount);
    const waveTotal = Math.max(0, items.length - waveBaseline);
    const waveDone = Math.max(0, finishedCount - waveBaseline) + transferringProgressSum;
    // #364: prefer the backend's real aggregate bytes over the item-count wave
    // (folder items enqueue lazily, so the wave denominator pegs near 100%).
    // See `computeFooterPercentage` for the full precedence + rationale.
    const wavePercentage = computeFooterPercentage(waveTotal, waveDone, transferringCount, activeBatchSnapshot);

    // Ordinary folder batches use their backend's fixed snapshot total. An
    // AeroSync plan already registered every row, including across bulk groups
    // and single-file fallback, so its complete queue is the stable denominator.
    const { completed: displayCompleted, total: displayTotal } = queueDisplayCounts(
        items,
        activeBatchSnapshot,
        transferringCount,
    );

    // Only render if visible AND has items
    if (!isVisible || items.length === 0) return null;

    return (
        <>
            <div className="fixed bottom-12 right-6 z-40 w-[33rem] max-h-[28rem] flex flex-col bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-700 rounded-lg shadow-2xl overflow-hidden font-mono text-xs">
                {/* Header - Terminal Style */}
                <div
                    className="flex items-center justify-between px-3 py-2 bg-gray-100 dark:bg-gray-800 border-b border-gray-300 dark:border-gray-700 cursor-pointer select-none"
                    onClick={() => setIsCollapsed(v => !v)}
                    title={isCollapsed ? t('ui.restore') : t('ui.minimize')}
                >
                    <div className="flex items-center gap-2">
                        {primaryType === 'upload'
                            ? <Upload size={14} className="text-cyan-400" />
                            : <Download size={14} className="text-orange-400" />
                        }
                        <span className="text-gray-700 dark:text-gray-300 font-medium">{t('transfer.queue')}</span>
                        <span className="text-gray-500 dark:text-gray-500">
                            [{displayCompleted}/{displayTotal}]
                        </span>
                    </div>
                    <div className="flex items-center gap-2">
                        {transferringCount > 0 && (
                            <span className="text-cyan-400 flex items-center gap-1">
                                <Loader2 size={10} className="animate-spin" />
                                {transferringCount}
                            </span>
                        )}
                        {stagedCount > 0 && (
                            <span className="text-amber-500">{t('transfer.stagedCount', { count: stagedCount })}</span>
                        )}
                        {pendingCount > 0 && (
                            <span className="text-gray-500 dark:text-gray-400">{t('transfer.pendingCount', { count: pendingCount })}</span>
                        )}
                        {errorCount > 0 && (
                            <span className="text-red-400">{t('transfer.failedCount', { count: errorCount })}</span>
                        )}

                        {/* Quick action buttons */}
                        <div className="flex items-center gap-0.5 ml-1 border-l border-gray-300 dark:border-gray-700 pl-2">
                            {onStartAll && stagedCount > 0 && (
                                <button
                                    onClick={(e) => { e.stopPropagation(); onStartAll(); }}
                                    className="p-1 rounded transition-colors text-amber-500 hover:text-amber-400 hover:bg-amber-900/30"
                                    title={t('transfer.startAll')}
                                >
                                    <Play size={13} />
                                </button>
                            )}
                            {onClearCompleted && (
                                <button
                                    onClick={(e) => { e.stopPropagation(); onClearCompleted(); }}
                                    disabled={completedCount === 0}
                                    className={`p-1 rounded transition-colors ${completedCount > 0 ? 'text-gray-500 dark:text-gray-400 hover:text-green-500 dark:hover:text-green-400 hover:bg-gray-200 dark:hover:bg-gray-700' : 'text-gray-300 dark:text-gray-700 cursor-not-allowed'}`}
                                    title={t('transfer.clearCompleted')}
                                >
                                    <Check size={13} />
                                </button>
                            )}
                            {onStopAll && (
                                <button
                                    data-testid={TID.queueStopAll}
                                    onClick={(e) => { e.stopPropagation(); onStopAll(); }}
                                    disabled={!forceStopMode && transferringCount === 0 && pendingCount === 0}
                                    className={`p-1 rounded transition-colors ${
                                        forceStopMode
                                            ? 'text-orange-400 hover:text-orange-300 hover:bg-orange-900/30'
                                            : (transferringCount > 0 || pendingCount > 0)
                                                ? 'text-red-500 hover:text-red-400 hover:bg-red-900/30'
                                                : 'text-gray-300 dark:text-gray-700 cursor-not-allowed'
                                    }`}
                                    title={forceStopMode ? t('transfer.forceStop') : t('transfer.stopAll')}
                                >
                                    {forceStopMode ? <Zap size={13} /> : <Square size={13} />}
                                </button>
                            )}
                            {onClear && (
                                <button
                                    onClick={(e) => { e.stopPropagation(); onClear(); }}
                                    disabled={items.length === 0}
                                    className={`p-1 rounded transition-colors ${items.length > 0 ? 'text-gray-500 dark:text-gray-400 hover:text-red-500 dark:hover:text-red-400 hover:bg-gray-200 dark:hover:bg-gray-700' : 'text-gray-300 dark:text-gray-700 cursor-not-allowed'}`}
                                    title={t('transfer.clearAll')}
                                >
                                    <Trash2 size={13} />
                                </button>
                            )}
                            <button
                                onClick={(e) => {
                                    e.stopPropagation();
                                    const lines = items.map((item, idx) => {
                                        const num = String(idx + 1).padStart(3, '0');
                                        const dir = item.type === 'upload' ? '\u2B06' : '\u2B07';
                                        const st = item.status === 'completed' ? '\u2714' : item.status === 'error' ? '\u2718' : item.status === 'transferring' ? '\u25B6' : '\u25CB';
                                        const folder = item.isFolder ? '\uD83D\uDCC1' : '';
                                        const count = item.isFolder && item.totalFiles ? ` ${item.completedFiles || 0}/${item.totalFiles}` : '';
                                        const sz = item.size > 0 ? ` ${(item.size / 1024).toFixed(1)} KB` : ' 0 B';
                                        const err = item.error ? ` [${item.error}]` : '';
                                        const time = item.startTime && item.endTime ? ` ${((item.endTime - item.startTime) / 1000).toFixed(1)}s` : '';
                                        return `${num} ${dir} ${st} ${folder}${item.filename}${count}${sz}${time}${err}`;
                                    }).join('\n');
                                    const header = `Transfer Queue [${displayCompleted}/${displayTotal}]`;
                                    void copyText(`${header}\n${lines}`).catch(() => undefined);
                                }}
                                disabled={items.length === 0}
                                className={`p-1 rounded transition-colors ${items.length > 0 ? 'text-gray-500 dark:text-gray-400 hover:text-blue-500 dark:hover:text-blue-400 hover:bg-gray-200 dark:hover:bg-gray-700' : 'text-gray-300 dark:text-gray-700 cursor-not-allowed'}`}
                                title={t('transfer.copyQueueToClipboard')}
                            >
                                <Copy size={13} />
                            </button>
                            <HeaderDropdown
                                onClear={onClear}
                                onClearCompleted={onClearCompleted}
                                onStopAll={onStopAll}
                                onStartAll={onStartAll}
                                onRetryAllFailed={onRetryAllFailed}
                                hasCompleted={completedCount > 0}
                                hasPending={transferringCount > 0 || pendingCount > 0}
                                hasItems={items.length > 0}
                                hasRetryable={items.some(item => retriedByRetryAll(item, canRetryItem))}
                                hasStaged={stagedCount > 0}
                            />
                            {/* Last in the row, so the top-right corner means the
                                same thing in both transfer windows (#364). */}
                            <button
                                onClick={(e) => { e.stopPropagation(); setIsCollapsed(v => !v); }}
                                className="p-1 rounded transition-colors text-gray-500 dark:text-gray-400 hover:text-gray-700 dark:hover:text-gray-200 hover:bg-gray-200 dark:hover:bg-gray-700"
                                title={isCollapsed ? t('ui.restore') : t('ui.minimize')}
                                aria-label={isCollapsed ? t('ui.restore') : t('ui.minimize')}
                                aria-expanded={!isCollapsed}
                            >
                                {isCollapsed ? <Plus size={13} /> : <Minus size={13} />}
                            </button>
                        </div>
                    </div>
                </div>

                {!isCollapsed && (
                <>

                {/* Pause Banner: shown when circuit breaker trips */}
                {isPaused && (
                    <div className="flex items-center justify-between px-3 py-2 bg-amber-900/30 border-b border-amber-700/50">
                        <div className="flex items-center gap-2 min-w-0">
                            <AlertTriangle size={14} className="text-amber-400 flex-shrink-0" />
                            <span className="text-amber-300 text-xs truncate">
                                {pauseReason || t('transfer.circuitBreaker.paused')}
                            </span>
                        </div>
                        <div className="flex items-center gap-1.5 flex-shrink-0 ml-2">
                            {onResume && (
                                <button
                                    onClick={(e) => { e.stopPropagation(); onResume(); }}
                                    className="px-2 py-1 text-[11px] bg-green-600 hover:bg-green-500 text-white rounded transition-colors flex items-center gap-1"
                                >
                                    <Play size={10} />
                                    {t('transfer.resumeAll')}
                                </button>
                            )}
                            {onStopAll && (
                                <button
                                    onClick={(e) => { e.stopPropagation(); onStopAll(); }}
                                    className="px-2 py-1 text-[11px] bg-red-600 hover:bg-red-500 text-white rounded transition-colors"
                                >
                                    {t('transfer.cancelAll')}
                                </button>
                            )}
                        </div>
                    </div>
                )}

                {/* TQ-7c: startup resume banner for journal-restored transfers (AeroSync-style). */}
                {restoredPendingCount > 0 && (onResumeRestored || onDiscardRestored) && (
                    <div className="mx-2 my-2 rounded-lg border border-amber-300 bg-amber-50 p-2.5 dark:border-amber-700 dark:bg-amber-900/20">
                        <div className="mb-1 flex items-center gap-2">
                            <RotateCcw size={14} className="text-amber-500 flex-shrink-0" />
                            <span className="text-xs font-semibold text-gray-800 dark:text-gray-100">
                                {t('transfer.restoredQueueTitle')}
                            </span>
                        </div>
                        <p className="mb-2 text-[11px] text-gray-600 dark:text-gray-400 leading-snug">
                            {t('transfer.restoredQueueDescription', {
                                count: String(restoredPendingCount),
                            })}
                        </p>
                        <div className="flex gap-2">
                            {onResumeRestored && (
                                <button
                                    type="button"
                                    onClick={(e) => { e.stopPropagation(); onResumeRestored(); }}
                                    className="inline-flex items-center gap-1 rounded bg-amber-500 px-2.5 py-1 text-[11px] font-medium text-white hover:bg-amber-600"
                                >
                                    <RotateCcw size={11} />
                                    {t('transfer.resumeRestoredAll')}
                                </button>
                            )}
                            {onDiscardRestored && (
                                <button
                                    type="button"
                                    onClick={(e) => { e.stopPropagation(); onDiscardRestored(); }}
                                    className="rounded bg-gray-200 px-2.5 py-1 text-[11px] font-medium hover:bg-gray-300 dark:bg-gray-700 dark:hover:bg-gray-600"
                                >
                                    {t('transfer.discardRestored')}
                                </button>
                            )}
                        </div>
                    </div>
                )}

                {/* Queue List - Terminal Output */}
                <div
                    ref={scrollRef}
                    onScroll={handleScroll}
                    className="flex-1 overflow-y-auto p-2 space-y-0.5 max-h-[24rem] scrollbar-thin scrollbar-thumb-gray-300 dark:scrollbar-thumb-gray-700 scrollbar-track-transparent"
                >
                    {/* Render only last 200 items for performance: older completed items are hidden */}
                    {items.length > 200 && (
                        <div className="text-center text-gray-400 dark:text-gray-600 text-[10px] py-1">
                            {t('transfer.earlierItemsHidden', { count: items.length - 200 })}
                        </div>
                    )}
                    {(items.length > 200 ? items.slice(-200) : items).map((item, index) => {
                        const realIndex = items.length > 200 ? items.length - 200 + index : index;
                        return (
                            <QueueItemRow
                                key={item.id}
                                item={item}
                                realIndex={realIndex}
                                t={t}
                                onContextMenu={handleContextMenu}
                                onStartItem={onStartItem}
                                onRetryItem={canRetryItem(item.id) ? onRetryItem : undefined}
                                onRemoveItem={onRemoveItem}
                            />
                        );
                    })}
                </div>

                {/* Footer: aggregate progress bar (AeroProgress: was a 1px file-count strip) */}
                <div className="px-3 py-2 border-t border-gray-200/60 dark:border-gray-700/60">
                    <TransferProgressBar
                        percentage={wavePercentage}
                        currentFile={Math.round(waveDone)}
                        totalFiles={waveTotal}
                        size="md"
                        variant={transferringCount > 0 ? 'gradient' : 'default'}
                        animated={transferringCount > 0}
                        batchCenter={<QueueElapsed items={items} />}
                    />
                </div>
                </>
                )}
            </div>

            {/* Context menu overlay */}
            {contextMenu && (
                <QueueContextMenu
                    x={contextMenu.x}
                    y={contextMenu.y}
                    item={contextMenu.item}
                    onRetry={canRetryItem(contextMenu.item.id) ? onRetryItem : undefined}
                    onRemove={onRemoveItem}
                    onStart={onStartItem}
                    onClose={() => setContextMenu(null)}
                />
            )}
        </>
    );
};

// Hook for managing transfer queue
let transferId = 0;

/** No account has this id: they count from 1. */
export const ACCOUNT_GONE = -1;

export const useTransferQueue = () => {
    const [items, setItemsState] = useState<TransferItem[]>([]);
    const itemsRef = useRef<TransferItem[]>([]);

    // Every write MUST go through setItems; never resync itemsRef from render state
    // (an effect resync loses updates landing between commit and passive effects).
    const setItems = useCallback((updater: TransferItem[] | ((prev: TransferItem[]) => TransferItem[])) => {
        const next = typeof updater === 'function' ? updater(itemsRef.current) : updater;
        itemsRef.current = next;
        setItemsState(next);
        return next;
    }, []);
    // The account in the window: `undefined` while it is not known, and then
    // only the rows queued meanwhile show. They are of the account that comes
    // next: a transfer of the previous one names it in each row it adds.
    const [account, setAccountState] = useState<number | null | undefined>(undefined);
    const accountRef = useRef<number | null | undefined>(undefined);
    const rowAccountRef = useRef<number | null | undefined>(undefined);
    // The last account that was known, for Stop while the account is read again.
    const lastAccountRef = useRef<number | null | undefined>(undefined);
    // The first account, which took the rows of nobody and takes the late ones.
    const adoptedByRef = useRef<number | undefined>(undefined);
    const isMine = (item: TransferItem) => item.account === accountRef.current;
    /** Whether Stop acts on the row. While the account is read again, as after
     *  an unlock, what it left running still stops. What an account that is gone
     *  left running stops from any window: nobody comes back to do it. */
    const isStoppable = (item: TransferItem) =>
        isMine(item) || item.account === ACCOUNT_GONE || (accountRef.current === undefined && item.account === lastAccountRef.current);
    const visibleItems = useMemo(() => items.filter(item => item.account === account), [items, account]);

    const [isVisible, setIsVisible] = useState(true);
    const userDismissedRef = useRef(false);
    // The accounts that got rows while they were not in the window.
    const newRowsForRef = useRef(new Set<number | null | undefined>());
    /** New rows open the panel, unless the user closed it: those of the account
     *  in the window now, those of another one when it comes in. */
    const showNewRows = (owners: (number | null | undefined)[]) => {
        if (owners.includes(accountRef.current)) {
            if (!userDismissedRef.current) setIsVisible(true);
        }
        for (const owner of owners) if (owner !== accountRef.current) newRowsForRef.current.add(owner);
    };

    const setAccount = useCallback((next: number | null | undefined) => {
        accountRef.current = next;
        rowAccountRef.current = next;
        setAccountState(next);
        if (next === undefined) return;
        if (next === null) adoptedByRef.current = undefined;
        else if (lastAccountRef.current === null) adoptedByRef.current = next;
        if (newRowsForRef.current.delete(next) && !userDismissedRef.current) setIsVisible(true);
        lastAccountRef.current = next;
        // Queued before the first account was known: they are its own.
        setItems(prev => prev.some(item => item.account === undefined)
            ? prev.map(item => item.account === undefined ? { ...item, account: next } : item)
            : prev);
    }, [setItems]);

    /** The first account was created: the rows of nobody are its own. Returns them. */
    const adoptLocalRows = useCallback((owner: number): string[] => {
        const adopted = itemsRef.current.filter(item => item.account === null).map(item => item.id);
        if (lastAccountRef.current === null) {
            lastAccountRef.current = owner;
            adoptedByRef.current = owner;
        }
        setItems(prev => prev.map(item => item.account === null ? { ...item, account: owner } : item));
        return adopted;
    }, [setItems]);

    /** Another account has this id now, as after an import: what the one that is
     *  gone has running goes on unseen, and its other rows go, which nobody could
     *  start or discard any more. */
    const retireRows = useCallback((gone: number) => {
        newRowsForRef.current.delete(gone);
        if (adoptedByRef.current === gone) adoptedByRef.current = ACCOUNT_GONE;
        setItems(prev => prev
            .filter(item => item.account !== gone || isInterruptibleTransfer(item))
            .map(item => item.account === gone ? { ...item, account: ACCOUNT_GONE } : item));
    }, [setItems]);

    // Nor does a batch that started before the first account add rows of nobody:
    // they go with its other rows, also when another account came in meanwhile.
    const withAccount = (options?: AddItemOptions): AddItemOptions =>
        ({ ...options, account: options?.account ?? (options?.account === null ? adoptedByRef.current : undefined) ?? rowAccountRef.current });

    /** Apply `change`, which keeps every row, to the account's rows alone. */
    const changeMine = (prev: TransferItem[], change: (mine: TransferItem[]) => TransferItem[], mine = isMine) => {
        const changed = new Map(change(prev.filter(mine)).map(item => [item.id, item]));
        return prev.map(item => changed.get(item.id) ?? item);
    };

    const autoHideTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);

    // Track active count for efficient allCompleted check (avoids .every() on 4000+ items)
    const activeCountRef = useRef(0);

    // Auto-hide after all transfers complete (5 seconds)
    useEffect(() => {
        // Fast check: count active items only when array changes
        let active = 0;
        for (const item of visibleItems) {
            if (item.status === 'pending' || item.status === 'transferring') {
                active++;
                if (active > 0) break; // Early exit: we only need to know if any are active
            }
        }
        activeCountRef.current = active;
        const allCompleted = visibleItems.length > 0 && active === 0;

        // Clear any existing timeout
        if (autoHideTimeoutRef.current) {
            clearTimeout(autoHideTimeoutRef.current);
            autoHideTimeoutRef.current = null;
        }

        if (allCompleted) {
            // Reset dismiss flag when all transfers finish
            userDismissedRef.current = false;
            // Auto-hide after 5 seconds when all done
            autoHideTimeoutRef.current = setTimeout(() => {
                setIsVisible(false);
            }, 5000);
        }

        return () => {
            if (autoHideTimeoutRef.current) {
                clearTimeout(autoHideTimeoutRef.current);
            }
        };
    }, [visibleItems]);

    const addItem = (
        filename: string,
        path: string,
        size: number,
        type: TransferType,
        options?: AddItemOptions,
    ): string => {
        const id = options?.id ?? `transfer-${++transferId}`;
        const owned = withAccount(options);
        setItems(prev => addItemHelper(prev, id, filename, path, size, type, owned));
        showNewRows([owned.account]);
        return id;
    };

    const addItems = (newItems: NewQueueItem[]): string[] => {
        const ids = newItems.map(item => item.options?.id ?? `transfer-${++transferId}`);
        const owned = newItems.map((item, index) => ({ ...item, id: ids[index], options: withAccount(item.options) }));
        setItems(prev => addItemsHelper(prev, owned));
        showNewRows(owned.map(item => item.options.account));
        return ids;
    };

    // TQ-3 staging lifecycle: promote a single staged entry to pending.
    // Used by the per-item Start button. No-op when the item is not staged.
    const startStaged = (id: string) => {
        setItems(prev => startStagedHelper(prev, id));
    };

    // TQ-3 staging lifecycle: promote every staged entry to pending in
    // current order. Used by the panel-header Start all button.
    const startAll = () => {
        setItems(prev => changeMine(prev, startAllHelper));
    };

    // TQ-3 staging lifecycle: reorder a staged entry within the queue. The
    // reorder is a priority hint only (UX spec section 8): the executor
    // runs `max_concurrent` transfers in parallel from pending, picking in
    // queue order. Entries already past staged are pinned by the executor
    // and the helper leaves them alone.
    const reorderStaged = (fromId: string, toIndex: number) => {
        setItems(prev => reorderHelper(prev, fromId, toIndex));
    };

    const updateStatus = (id: string, status: TransferStatus, progress?: number, error?: string) => {
        setItems(prev => updateTransferStatus(prev, id, status, progress, error));
    };

    const startTransfer = (id: string) => updateStatus(id, 'transferring', 0);
    // Per-item live progress: carries the real per-file byte speed alongside the
    // percentage so the Transfer Queue panel can show speed, not just a bar.
    const setProgress = (id: string, progress: number, speedBps?: number) =>
        setItems(prev => applyItemProgress(prev, id, progress, speedBps));
    const completeTransfer = (id: string) => updateStatus(id, 'completed', 100);
    // Central redaction: every caller's error text (queue row, tooltip, copy)
    // drops the classification tag and any credential query param here.
    const failTransfer = (id: string, error: string) => updateStatus(id, 'error', undefined, sanitizeTransferErrorText(error));
    // A row the user stopped: marked `cancelled`, so no retry and no journal
    // reads the translated label to know it.
    const cancelTransfer = (id: string, label: string) =>
        setItems(prev => cancelTransferHelper(prev, id, label));

    // Update folder transfer progress (total files and completed count)
    const updateFolderProgress = (id: string, totalFiles: number, completedFiles: number) => {
        setItems(prev => prev.map(item =>
            item.id === id
                ? {
                    ...item,
                    totalFiles,
                    completedFiles,
                    progress: totalFiles > 0 ? Math.round((completedFiles / totalFiles) * 100) : 0
                }
                : item
        ));
    };

    // Mark item as folder
    const markAsFolder = (id: string, totalFiles?: number) => {
        setItems(prev => prev.map(item =>
            item.id === id
                ? { ...item, isFolder: true, totalFiles: totalFiles || 0, completedFiles: 0 }
                : item
        ));
    };

    const clear = () => {
        setItems(prev => prev.filter(item => !isMine(item)));
        setIsVisible(false);
    };

    const clearCompleted = () => {
        setItems(prev => dropRows(prev, item => item.status === 'completed' && isMine(item), isMine));
    };

    // Soft cancel: stop only pending items, let current transfer finish
    const stopPending = () => {
        setItems(prev => changeMine(prev, mine => stopItemsHelper(mine, ['pending'], 'Stopped by user'), isStoppable));
    };

    // Hard cancel: stop everything including current transfer
    const stopAll = () => {
        setItems(prev => changeMine(prev, mine => stopItemsHelper(mine, ['pending', 'transferring'], 'Stopped by user'), isStoppable));
    };

    /** Whether a row of an account that is not in the window is transferring and
     *  none of this one: the backend's Stop, which stops whatever runs, would
     *  stop it. An account that is gone has no say in it. */
    const onlyOthersTransferNow = () => {
        const running = itemsRef.current.filter(item => item.status === 'transferring');
        return running.some(item => !isStoppable(item))
            && !running.some(item => isStoppable(item) && item.account !== ACCOUNT_GONE);
    };
    /** Whether Stop has a row to act on in one of these states. */
    const canStop = (...states: TransferStatus[]) =>
        itemsRef.current.some(item => states.includes(item.status) && isStoppable(item));

    const removeItem = (id: string) => {
        setItems(prev => dropRows(prev, item => item.id === id, isMine));
    };
    /** Whether the row belongs to the account in the window. */
    const isMineNow = useCallback((id: string) => {
        const item = itemsRef.current.find(row => row.id === id);
        return !!item && item.account === accountRef.current;
    }, []);
    const getItemNow = useCallback((id: string) => itemsRef.current.find(item => item.id === id), []);

    const retryItem = (id: string) => {
        setItems(prev => prev.map(item =>
            item.id === id
                ? { ...item, status: 'pending' as TransferStatus, restored: false, error: undefined, cancelled: undefined, progress: undefined, startTime: Date.now(), groupStart: undefined, endTime: undefined }
                : item
        ));
    };

    // Re-queue the failed items that can be repeated (see `retriedByRetryAll`): returns IDs for retry callback execution.
    // Derived from the current queue state ref so synchronous and batched updates stay aligned.
    const retryAllFailed = (canRetry: (id: string) => boolean): string[] => {
        const { next, ids } = retryAllFailedHelper(itemsRef.current.filter(isMine), canRetry);
        if (ids.length === 0) return [];
        setItems(prev => changeMine(prev, () => next));
        return ids;
    };

    // TQ-7c: ids of restored+pending items (for Resume all / banner).
    // Snapshot is taken from current state ref; callers fire retry callbacks after.
    const getRestoredPendingIds = (): string[] => listRestoredPendingIds(itemsRef.current.filter(isMine));

    // TQ-7c: clear restored badges (hides the startup banner after Resume all).
    const clearRestoredFlags = (ids?: string[]) => {
        setItems(prev => changeMine(prev, mine => clearRestoredFlagsHelper(mine, ids)));
    };

    // TQ-7c: discard restored pending items; returns removed ids for cleanup.
    // Snapshot ids from the state ref so batched updates stay aligned.
    const discardRestored = (): string[] => {
        const { removedIds } = removeRestoredPendingHelper(itemsRef.current.filter(isMine));
        if (removedIds.length === 0) return [];
        const removed = new Set(removedIds);
        setItems(prev => prev.filter(item => !removed.has(item.id)));
        return removedIds;
    };

    // Simple toggle for manual control
    const toggle = () => {
        // Cancel any auto-hide when user manually toggles
        if (autoHideTimeoutRef.current) {
            clearTimeout(autoHideTimeoutRef.current);
            autoHideTimeoutRef.current = null;
        }
        setIsVisible(v => {
            const next = !v;
            // Closing remembers the choice (new items stop popping the panel
            // open); opening it again forgets it, as the removed one-way
            // show() of the progress card did.
            userDismissedRef.current = !next;
            return next;
        });
    };

    // Check if there's any active transfer. STAGED entries are intentionally
    // excluded: they do not consume executor slots (UX spec section 1).
    // Synchronous quit/completion checks also exclude idle journal-restored
    // rows that the user has not retried or resumed yet.
    const hasActiveTransfers = items.some(i => i.status === 'transferring' || i.status === 'pending');
    const hasActiveTransfersNow = useCallback(
        () => itemsRef.current.some(isInterruptibleTransfer),
        [],
    );

    // TQ-3: number of staged entries waiting on an explicit Start. Surfaced
    // separately so the panel header can show "{N} staged" without
    // conflating with the active count.
    const stagedTransferCount = visibleItems.reduce(
        (n, i) => (i.status === 'staged' ? n + 1 : n),
        0,
    );

    return {
        /** Every row, also of an account that is not in the window: its running
         *  transfers go on, and its journal keeps them. */
        items,
        /** The same rows as of this moment, also before the next render. */
        get itemsNow() { return itemsRef.current; },
        /** The rows of the account in the window: what is shown. */
        visibleItems,
        account,
        setAccount,
        adoptLocalRows,
        retireRows,
        /** The account a transfer that starts now is for. Read when asked, not
         *  when this object was made. */
        get rowAccount() { return rowAccountRef.current; },
        isMineNow,
        isVisible,
        hasActiveTransfers,
        hasActiveTransfersNow,
        stagedTransferCount,
        addItem,
        addItems,
        startTransfer,
        setProgress,
        completeTransfer,
        failTransfer,
        cancelTransfer,
        updateFolderProgress,
        markAsFolder,
        clear,
        clearCompleted,
        stopPending,
        stopAll,
        onlyOthersTransferNow,
        canStop,
        removeItem,
        getItemNow,
        retryItem,
        retryAllFailed,
        getRestoredPendingIds,
        clearRestoredFlags,
        discardRestored,
        toggle,
        // TQ-3 staging lifecycle
        startStaged,
        startAll,
        reorderStaged,
    };
};

export default TransferQueue;
