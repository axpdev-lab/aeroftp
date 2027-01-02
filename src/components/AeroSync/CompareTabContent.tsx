// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import {
    ArrowLeftRight,
    ArrowRight,
    ChevronDown,
    ChevronRight,
    Equal,
    FileJson,
    FileSpreadsheet,
    FileWarning,
    type LucideIcon,
} from 'lucide-react';
import { pickSave } from '../../utils/pickPath';
import { writeTextFile } from '@tauri-apps/plugin-fs';
import type {
    CompareBucket,
    CompareResult,
    CompareResultEntry,
} from '../../utils/compareEndpoints';
import { unlistedEntryCount } from '../../utils/compareEndpoints';
import { entriesThatWillNotFit, type ProviderFileLimits } from '../../utils/providerFileLimits';
import {
    buildCompareExportRows,
    compareExportFilename,
    compareRowsToCsv,
    compareRowsToJson,
} from '../../utils/compareExport';
import { formatBytes } from '../../utils/formatters';
import { CompareScanState } from './CompareScanState';
import { LeftOutNotice, SavedVersionsNotice } from '../LeftOutNotice';
import { useTranslation } from '../../i18n';
import {
    bucketDescriptionLabel,
    bucketNameLabel,
    comparePolicyLabel,
    resolveLabel,
} from '../../utils/syncDirectionLabels';

interface CompareTabContentProps {
    result: CompareResult | null;
    /** The result was filtered after its scan: the identical count is the scan's. */
    narrowed?: boolean;
    /** GAP-5: true while the recursive connected-remote scan is running. */
    loading?: boolean;
    scanProgressId?: string;
    /** The last compare was stopped by the user. */
    stopped?: boolean;
    /** Why the last compare was refused. */
    refused?: string;
    /** Start the recursive compare; absent when there is no pair to compare. */
    onStartCompare?: () => void;
    /** Stop the recursive compare that is running. */
    onStopCompare?: () => void;
    leftLabel: string;
    rightLabel: string;
    pairKind?: string | null;
    canMirrorLeftToRight: boolean;
    canMirrorRightToLeft: boolean;
    onApplyMirrorLeftToRight: (entries: CompareResultEntry[]) => void;
    onApplyMirrorRightToLeft: (entries: CompareResultEntry[]) => void;
    /**
     * #347: the remote's documented single-file and name limits, or null when
     * it documents none. Entries a mirror would send past them are listed
     * before the sync instead of failing during it.
     */
    remoteLimits?: ProviderFileLimits | null;
    /** The remote folder being compared, for the whole-path limits. */
    remoteBasePath?: string;
}

const BUCKET_ORDER: CompareBucket[] = [
    'only-left',
    'newer-left',
    'only-right',
    'newer-right',
    'conflict',
    'same',
];

/** Look of each bucket; its name and description come from the locale
 *  (`bucketNameLabel` / `bucketDescriptionLabel`), shared with the Plan tab. */
const BUCKET_META: Record<CompareBucket, {
    accentClass: string;
    icon: LucideIcon;
}> = {
    'only-left': {
        accentClass: 'border-l-emerald-400 bg-emerald-50/60 dark:border-l-emerald-500 dark:bg-emerald-900/20',
        icon: ArrowRight,
    },
    'newer-left': {
        accentClass: 'border-l-sky-400 bg-sky-50/60 dark:border-l-sky-500 dark:bg-sky-900/20',
        icon: ArrowRight,
    },
    'only-right': {
        accentClass: 'border-l-amber-400 bg-amber-50/60 dark:border-l-amber-500 dark:bg-amber-900/20',
        icon: ArrowRight,
    },
    'newer-right': {
        accentClass: 'border-l-orange-400 bg-orange-50/60 dark:border-l-orange-500 dark:bg-orange-900/20',
        icon: ArrowRight,
    },
    conflict: {
        accentClass: 'border-l-rose-400 bg-rose-50/60 dark:border-l-rose-500 dark:bg-rose-900/20',
        icon: FileWarning,
    },
    same: {
        accentClass: 'border-l-gray-300 bg-gray-50/60 dark:border-l-gray-600 dark:bg-gray-800/40',
        icon: Equal,
    },
};

const MAX_PREVIEW_ROWS = 80;

const formatTimestamp = (mtime?: number | null): string => {
    if (typeof mtime !== 'number' || !Number.isFinite(mtime) || mtime <= 0) return '-';
    try {
        return new Date(mtime).toLocaleString();
    } catch {
        return '-';
    }
};

const formatSize = (size?: number | null): string => {
    if (typeof size !== 'number' || !Number.isFinite(size)) return '-';
    return formatBytes(Math.max(0, size));
};

// EF-21 (#347): out-of-sync ratio for the Compare summary. Guards a zero
// denominator (empty comparison) by rendering an em dash. Shows an integer
// when the value is clean, otherwise one decimal place.
const formatOutOfSyncPct = (numerator: number, denominator: number): string => {
    if (!Number.isFinite(denominator) || denominator <= 0) return '—';
    const pct = (Math.max(0, numerator) / denominator) * 100;
    if (!Number.isFinite(pct)) return '—';
    const rounded = Math.round(pct * 10) / 10;
    return `${Number.isInteger(rounded) ? rounded.toFixed(0) : rounded.toFixed(1)}%`;
};

interface BucketSectionProps {
    bucket: CompareBucket;
    entries: CompareResultEntry[];
    /**
     * Entries the scan classified into this bucket, which is not always the
     * number of rows: the recursive path counts identical files without
     * sending one row each. Always the bucket's `stats.count`, never
     * `entries.length`.
     */
    count: number;
    bytes: number;
    initiallyOpen: boolean;
}

const BucketSection: React.FC<BucketSectionProps> = ({ bucket, entries, count, bytes, initiallyOpen }) => {
    const t = useTranslation();
    const [open, setOpen] = React.useState(initiallyOpen);
    const meta = BUCKET_META[bucket];
    const Icon = meta.icon;
    const truncated = entries.length > MAX_PREVIEW_ROWS;
    const visible = truncated ? entries.slice(0, MAX_PREVIEW_ROWS) : entries;
    const unlisted = unlistedEntryCount(count, entries.length);

    return (
        <div className={`rounded-md border-l-4 border border-gray-200 dark:border-gray-700 ${meta.accentClass}`}>
            <button
                type="button"
                onClick={() => setOpen((value) => !value)}
                className="flex w-full items-center justify-between gap-3 px-3 py-2 text-left"
                aria-expanded={open}
            >
                <div className="flex min-w-0 items-center gap-2">
                    <Icon size={14} className="shrink-0 text-gray-600 dark:text-gray-300" />
                    <span className="truncate text-sm font-semibold text-gray-800 dark:text-gray-100">
                        {resolveLabel(t, bucketNameLabel(bucket))}
                    </span>
                    <span className="rounded-full bg-white/70 px-2 py-0.5 text-[11px] font-medium text-gray-700 shadow-sm dark:bg-gray-900/40 dark:text-gray-200">
                        {count}
                    </span>
                    <span className="text-[11px] text-gray-500 dark:text-gray-400">{formatBytes(bytes)}</span>
                </div>
                {open ? (
                    <ChevronDown size={14} className="text-gray-500 dark:text-gray-400" />
                ) : (
                    <ChevronRight size={14} className="text-gray-500 dark:text-gray-400" />
                )}
            </button>
            {open && (
                <div className="border-t border-gray-200 px-3 py-2 dark:border-gray-700">
                    <p className="mb-2 text-[11px] text-gray-500 dark:text-gray-400">{resolveLabel(t, bucketDescriptionLabel(bucket))}</p>
                    {entries.length === 0 ? (
                        <p className="text-xs italic text-gray-400 dark:text-gray-500">
                            {unlisted > 0
                                ? (t('aerosync.compareTable.countedNotListed') || 'Counted but not listed: the scan reports identical files as a total instead of one row each, so large trees stay fast.')
                                : (t('aerosync.compareTable.noEntries') || 'No entries.')}
                        </p>
                    ) : (
                        <div className="max-h-48 overflow-y-auto rounded-md border border-gray-200 bg-white/60 dark:border-gray-700 dark:bg-gray-900/30">
                            <table className="w-full text-[11px]">
                                <thead className="sticky top-0 bg-gray-100 text-left text-gray-600 dark:bg-gray-800 dark:text-gray-300">
                                    <tr>
                                        <th className="px-2 py-1 font-medium">{t('aerosync.compareTable.name') || 'Name'}</th>
                                        <th className="px-2 py-1 font-medium text-right">{t('aerosync.compareTable.leftSize') || 'Left size'}</th>
                                        <th className="px-2 py-1 font-medium text-right">{t('aerosync.compareTable.rightSize') || 'Right size'}</th>
                                        <th className="px-2 py-1 font-medium">{t('aerosync.compareTable.leftModified') || 'Left modified'}</th>
                                        <th className="px-2 py-1 font-medium">{t('aerosync.compareTable.rightModified') || 'Right modified'}</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    {visible.map((entry) => (
                                        <tr key={entry.relativePath ?? entry.name} className="border-t border-gray-100 dark:border-gray-700/60">
                                            <td className="px-2 py-1 font-mono text-gray-800 dark:text-gray-200">
                                                {entry.relativePath ?? entry.name}
                                            </td>
                                            <td className="px-2 py-1 text-right text-gray-600 dark:text-gray-300">
                                                {entry.bucket === 'only-right' ? '-' : entry.leftIsDir ? (t('aerosync.compareTable.folder') || 'folder') : formatSize(entry.leftSize)}
                                            </td>
                                            <td className="px-2 py-1 text-right text-gray-600 dark:text-gray-300">
                                                {entry.bucket === 'only-left' ? '-' : entry.rightIsDir ? (t('aerosync.compareTable.folder') || 'folder') : formatSize(entry.rightSize)}
                                            </td>
                                            <td className="px-2 py-1 text-gray-500 dark:text-gray-400">
                                                {formatTimestamp(entry.leftMtimeMs)}
                                            </td>
                                            <td className="px-2 py-1 text-gray-500 dark:text-gray-400">
                                                {formatTimestamp(entry.rightMtimeMs)}
                                            </td>
                                        </tr>
                                    ))}
                                </tbody>
                            </table>
                            {truncated && (
                                <p className="border-t border-gray-200 px-3 py-1 text-[11px] text-gray-500 dark:border-gray-700 dark:text-gray-400">
                                    {t('aerosync.compareTable.shown', { shown: MAX_PREVIEW_ROWS, total: entries.length }) || `Shown: ${MAX_PREVIEW_ROWS} of ${entries.length}`}
                                </p>
                            )}
                            {unlisted > 0 && (
                                <p className="border-t border-gray-200 px-3 py-1 text-[11px] text-gray-500 dark:border-gray-700 dark:text-gray-400">
                                    {t('aerosync.compareTable.moreNotListed', { count: unlisted }) || `Counted but not listed: ${unlisted}`}
                                </p>
                            )}
                        </div>
                    )}
                </div>
            )}
        </div>
    );
};

export const CompareTabContent: React.FC<CompareTabContentProps> = ({
    result,
    narrowed,
    loading,
    scanProgressId,
    stopped,
    refused,
    onStartCompare,
    onStopCompare,
    leftLabel,
    rightLabel,
    pairKind,
    canMirrorLeftToRight,
    canMirrorRightToLeft,
    onApplyMirrorLeftToRight,
    onApplyMirrorRightToLeft,
    remoteLimits = null,
    remoteBasePath = '',
}) => {
    const t = useTranslation();
    const wontFit = React.useMemo(
        () => entriesThatWillNotFit(result, pairKind, remoteLimits, remoteBasePath),
        [result, pairKind, remoteLimits, remoteBasePath],
    );

    // Hooks must run unconditionally: the recursive connected-remote scan
    // (GAP-5) flips `result` from null to a value while this component stays
    // mounted, so an early return above a hook would change the hook count
    // between renders. Each memo guards the null case instead.
    const policyLabel = resolveLabel(t, comparePolicyLabel(result?.appliedOptions.policy));

    const leftToRightEntries = React.useMemo(
        () => (result
            ? [...result.buckets['only-left'], ...result.buckets['newer-left']]
            : []),
        [result],
    );
    const rightToLeftEntries = React.useMemo(
        () => (result
            ? [...result.buckets['only-right'], ...result.buckets['newer-right']]
            : []),
        [result],
    );

    // GAP-9c: dry-run export of the compare result (#149, migrated from the
    // legacy SyncPanel). The unified compare carries a recursive
    // `relativePath`, so the export covers nested entries the legacy flat
    // export missed.
    const [exportError, setExportError] = React.useState<string | null>(null);
    // A second click while the save dialog is open must not open another one.
    const exporting = React.useRef(false);
    const runExport = async (format: 'json' | 'csv'): Promise<void> => {
        if (!result || result.entries.length === 0 || exporting.current) return;
        exporting.current = true;
        setExportError(null);
        try {
            const filePath = await pickSave({
                defaultPath: compareExportFilename(format),
                filters: format === 'json'
                    ? [{ name: 'JSON', extensions: ['json'] }]
                    : [{ name: 'CSV', extensions: ['csv'] }],
            });
            if (filePath) {
                const rows = buildCompareExportRows(result);
                await writeTextFile(filePath, format === 'json' ? compareRowsToJson(rows) : compareRowsToCsv(rows));
            }
        } catch (error) {
            setExportError(String(error));
        } finally {
            exporting.current = false;
        }
    };
    if (!result) {
        if (loading || onStartCompare) {
            return (
                <CompareScanState
                    loading={!!loading}
                    scanProgressId={scanProgressId}
                    stopped={stopped}
                    refused={refused}
                    leftLabel={leftLabel}
                    rightLabel={rightLabel}
                    onStart={onStartCompare}
                    onStop={onStopCompare}
                />
            );
        }
        return (
            <div className="p-6 text-center text-sm text-gray-500 dark:text-gray-400">
                {t('aerosync.compareUnavailable') || 'Open a second panel or a remote connection to compare.'}
            </div>
        );
    }

    // "0% out of sync" would call the sides equal while something was left out.
    const outOfSyncPct = (differing: number, total: number): string =>
        formatOutOfSyncPct(differing, differing === 0 && result.leftOut?.length ? 0 : total);

    return (
        <div className="flex flex-col">
            <LeftOutNotice paths={result.leftOut} className="mx-4 mt-3" />
            <SavedVersionsNotice paths={result.savedVersions} className="mx-4 mt-3" />
            {narrowed && (
                <p className="border-b border-gray-200 px-4 py-2 text-[11px] text-gray-500 dark:border-gray-700 dark:text-gray-400">
                    {t('aerosync.narrowedNote') || 'Filtered with new exclusions without a rescan. The identical count is still the one from the scan.'}
                </p>
            )}
            <div className="grid gap-3 px-4 py-3 sm:grid-cols-3">
                <div className="rounded-md bg-gray-50 p-3 dark:bg-gray-900/40">
                    <div className="text-[11px] uppercase tracking-wide text-gray-500 dark:text-gray-400">
                        {t('aerosync.totalEntries') || 'Total entries'}
                    </div>
                    <div className="font-semibold text-gray-900 dark:text-white">{result.totals.count}</div>
                </div>
                <div className="rounded-md bg-gray-50 p-3 dark:bg-gray-900/40">
                    <div className="text-[11px] uppercase tracking-wide text-gray-500 dark:text-gray-400">
                        {t('aerosync.differences') || 'Differences'}
                    </div>
                    <div className="font-semibold text-gray-900 dark:text-white">
                        {result.totals.count - result.stats.same.count}
                    </div>
                </div>
                <div className="rounded-md bg-gray-50 p-3 dark:bg-gray-900/40">
                    <div className="text-[11px] uppercase tracking-wide text-gray-500 dark:text-gray-400">
                        {t('aerosync.totalBytes') || 'Total bytes'}
                    </div>
                    <div className="font-semibold text-gray-900 dark:text-white">{formatBytes(result.totals.bytes)}</div>
                </div>
                <div className="rounded-md bg-gray-50 p-3 dark:bg-gray-900/40">
                    <div className="text-[11px] uppercase tracking-wide text-gray-500 dark:text-gray-400">
                        {t('aerosync.outOfSyncItemsPct') || 'Items out of sync'}
                    </div>
                    <div className="font-semibold text-gray-900 dark:text-white">
                        {outOfSyncPct(result.totals.count - result.stats.same.count, result.totals.count)}
                    </div>
                </div>
                <div className="rounded-md bg-gray-50 p-3 dark:bg-gray-900/40">
                    <div className="text-[11px] uppercase tracking-wide text-gray-500 dark:text-gray-400">
                        {t('aerosync.outOfSyncBytesPct') || 'Bytes out of sync'}
                    </div>
                    <div className="font-semibold text-gray-900 dark:text-white">
                        {outOfSyncPct(result.totals.bytes - result.stats.same.bytes, result.totals.bytes)}
                    </div>
                </div>
            </div>

            <div className="px-4 pb-2 text-[11px] text-gray-500 dark:text-gray-400">
                {leftLabel} <ArrowLeftRight size={11} className="inline align-middle" /> {rightLabel}
                <span className="mx-1">&middot;</span>
                {policyLabel}
                {pairKind ? <span className="ml-1">&middot; {pairKind}</span> : null}
            </div>

            <div className="max-h-[50vh] space-y-2 overflow-y-auto px-4 pb-3">
                {wontFit.length > 0 && remoteLimits && (
                    <div className="rounded-md border border-l-4 border-gray-200 border-l-red-500 bg-red-50/60 p-2 text-xs dark:border-gray-700 dark:border-l-red-500 dark:bg-red-900/20">
                        <div className="flex items-center gap-1.5 font-medium text-red-700 dark:text-red-300">
                            <FileWarning size={13} />
                            {t('aerosync.compareWontFitTitle', {
                                count: wontFit.length,
                                name: pairKind === 'remote-local' ? leftLabel : rightLabel,
                            })}
                        </div>
                        <p className="mt-0.5 text-gray-600 dark:text-gray-400">{t('aerosync.compareWontFitHint')}</p>
                        <ul className="mt-1.5 space-y-0.5">
                            {wontFit.slice(0, MAX_PREVIEW_ROWS).map(({ entry, reasons, size }) => (
                                <li key={entry.relativePath ?? entry.name} className="flex flex-wrap items-baseline gap-x-2 font-mono text-[11px]">
                                    <span className="break-all text-gray-800 dark:text-gray-200">{entry.relativePath ?? entry.name}</span>
                                    {reasons.includes('too-large') && remoteLimits.maxFileSize !== null && (
                                        <span className="text-red-600 dark:text-red-400">
                                            {t('aerosync.compareWontFitTooLarge', { size: formatSize(size), limit: formatBytes(remoteLimits.maxFileSize) })}
                                        </span>
                                    )}
                                    {reasons.includes('path-too-long') && (
                                        <span className="text-red-600 dark:text-red-400">
                                            {remoteLimits.maxPathBytes !== null
                                                ? t('aerosync.compareWontFitPathBytes', { count: remoteLimits.maxPathBytes })
                                                : t('aerosync.compareWontFitPathChars', { count: remoteLimits.maxPathChars ?? 0 })}
                                        </span>
                                    )}
                                    {reasons.includes('name-too-long') && (
                                        <span className="text-red-600 dark:text-red-400">
                                            {remoteLimits.maxNameBytes !== null
                                                ? t('aerosync.compareWontFitNameBytes', { count: remoteLimits.maxNameBytes })
                                                : t('aerosync.compareWontFitNameChars', { count: remoteLimits.maxNameChars ?? 0 })}
                                        </span>
                                    )}
                                </li>
                            ))}
                        </ul>
                    </div>
                )}
                {BUCKET_ORDER.map((bucket) => (
                    <BucketSection
                        key={bucket}
                        bucket={bucket}
                        entries={result.buckets[bucket]}
                        count={result.stats[bucket].count}
                        bytes={result.stats[bucket].bytes}
                        initiallyOpen={bucket !== 'same' && result.buckets[bucket].length > 0}
                    />
                ))}
            </div>

            <div className="flex flex-col gap-2 border-t border-gray-200 px-4 py-3 dark:border-gray-700 sm:flex-row sm:items-center sm:justify-between">
                <p className="text-[11px] text-gray-500 dark:text-gray-400">
                    {t('aerosync.mirrorHint') || 'Mirror buttons transfer the matching entries. They do not stage them for review.'}
                    {exportError && (
                        <span role="alert" className="mt-1 block text-red-600 dark:text-red-400">
                            {t('aerosync.exportFailed', { error: exportError }) || `Could not write the export: ${exportError}`}
                        </span>
                    )}
                </p>
                <div className="flex flex-wrap justify-end gap-2">
                    <button
                        type="button"
                        onClick={() => void runExport('json')}
                        disabled={result.entries.length === 0}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-gray-300 px-2.5 py-2 text-xs font-medium text-gray-600 transition-colors hover:bg-gray-50 disabled:opacity-40 dark:border-gray-600 dark:text-gray-300 dark:hover:bg-gray-700"
                    >
                        <FileJson size={13} />
                        {t('syncPanel.exportJSON') || 'Export JSON'}
                    </button>
                    <button
                        type="button"
                        onClick={() => void runExport('csv')}
                        disabled={result.entries.length === 0}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-gray-300 px-2.5 py-2 text-xs font-medium text-gray-600 transition-colors hover:bg-gray-50 disabled:opacity-40 dark:border-gray-600 dark:text-gray-300 dark:hover:bg-gray-700"
                    >
                        <FileSpreadsheet size={13} />
                        {t('syncPanel.exportCSV') || 'Export CSV'}
                    </button>
                    <button
                        type="button"
                        onClick={() => onApplyMirrorRightToLeft(rightToLeftEntries)}
                        disabled={!canMirrorRightToLeft || rightToLeftEntries.length === 0}
                        className="inline-flex items-center gap-2 rounded-lg bg-gray-700 px-3 py-2 text-sm text-white transition-colors hover:bg-gray-800 disabled:opacity-40"
                    >
                        &larr; {t('aerosync.mirrorRightToLeft') || 'Mirror right to left'} ({rightToLeftEntries.length})
                    </button>
                    <button
                        type="button"
                        onClick={() => onApplyMirrorLeftToRight(leftToRightEntries)}
                        disabled={!canMirrorLeftToRight || leftToRightEntries.length === 0}
                        className="inline-flex items-center gap-2 rounded-lg bg-blue-600 px-3 py-2 text-sm text-white transition-colors hover:bg-blue-700 disabled:opacity-40"
                    >
                        {t('aerosync.mirrorLeftToRight') || 'Mirror left to right'} ({leftToRightEntries.length}) &rarr;
                    </button>
                </div>
            </div>
        </div>
    );
};

export default CompareTabContent;
