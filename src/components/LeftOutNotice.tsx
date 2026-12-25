// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { AlertTriangle } from 'lucide-react';
import { useTranslation } from '../i18n';

/** A home folder can hold thousands of links: the count says them all. */
export const MAX_LEFT_OUT_ROWS = 80;

/**
 * Names what a sync or a compare left out (links, paths it could not read).
 * No row covers them, so without this an empty list of differences would read
 * as two identical sides.
 */
export function LeftOutNotice({ paths, className = '' }: { paths?: string[]; className?: string }) {
    const t = useTranslation();
    if (!paths || paths.length === 0) return null;
    return (
        <div role="status" className={`rounded-md border border-amber-300 bg-amber-50 p-2 text-xs text-amber-900 dark:border-amber-700 dark:bg-amber-900/20 dark:text-amber-200 ${className}`}>
            <p className="flex items-start gap-1.5">
                <AlertTriangle size={13} className="mt-0.5 shrink-0" />
                <span>{t('syncPanel.leftOut', { count: paths.length })}</span>
            </p>
            <ul className="mt-1.5 max-h-24 overflow-y-auto break-all font-mono text-[11px]">
                {paths.slice(0, MAX_LEFT_OUT_ROWS).map(path => <li key={path}>{path}</li>)}
                {paths.length > MAX_LEFT_OUT_ROWS && <li>+{paths.length - MAX_LEFT_OUT_ROWS}</li>}
            </ul>
        </div>
    );
}
