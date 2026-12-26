// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useTranslation } from '../i18n';
import { LeftOutNotice, MAX_LEFT_OUT_ROWS } from './LeftOutNotice';

export interface CloudSkippedEntry {
    path: string;
    reason: string;
    is_dir: boolean;
    needs_review?: boolean;
    left_out?: boolean;
    /** Left for a later cycle: the two sides still differ. */
    deferred?: boolean;
}

/** Keep the names and manual decision visible without treating a safe skip as a failed sync. */
export function CloudReviewNotice({ entries, errors = [] }: { entries: CloudSkippedEntry[]; errors?: string[] }) {
    const t = useTranslation();
    const files = entries.filter(entry => entry.needs_review);
    // Two pairs can hold a link of the same name.
    const leftOut = [...new Set(entries.filter(entry => entry.left_out).map(entry => entry.path))];
    // A file the scan could not read twice is an error too, in the same words.
    const deferred = [...new Set(entries.filter(entry => entry.deferred).map(entry => `${entry.path}: ${entry.reason}`))]
        .filter(row => !errors.includes(row));
    if (files.length === 0 && errors.length === 0 && leftOut.length === 0 && deferred.length === 0) return null;
    return (
        <>
        {errors.length > 0 && <div role="alert" className="mb-4 max-h-32 overflow-y-auto rounded border border-red-400 bg-red-50 p-3 text-sm text-red-900 dark:bg-red-900/20 dark:text-red-200">
            <ul>{errors.map((error, index) => <li key={index}>{error}</li>)}</ul>
        </div>}
        {files.length > 0 &&
        <div role="alert" className="mb-4 rounded-lg border border-amber-300 bg-amber-50 p-3 text-sm text-amber-900 dark:border-amber-700 dark:bg-amber-900/20 dark:text-amber-200">
            <p>{t('cloud.untrackedDestinationFiles', { count: files.length })}</p>
            <ul className="mt-2 max-h-24 overflow-y-auto break-all font-mono text-xs">
                {files.map((entry, index) => <li key={`${index}:${entry.path}`}>{entry.path}</li>)}
            </ul>
        </div>}
        {deferred.length > 0 &&
        <div role="status" className="mb-4 rounded-md border border-amber-300 bg-amber-50 p-2 text-xs text-amber-900 dark:border-amber-700 dark:bg-amber-900/20 dark:text-amber-200">
            <p>{t('syncPanel.reportSkipped')}: {deferred.length}</p>
            <ul className="mt-1.5 max-h-24 overflow-y-auto break-words">
                {deferred.slice(0, MAX_LEFT_OUT_ROWS).map(row => <li key={row}>{row}</li>)}
                {deferred.length > MAX_LEFT_OUT_ROWS && <li>+{deferred.length - MAX_LEFT_OUT_ROWS}</li>}
            </ul>
        </div>}
        <LeftOutNotice paths={leftOut} className="mb-4" />
        </>
    );
}
