// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useState } from 'react';
import { AlertTriangle, Info } from 'lucide-react';
import { useTranslation } from '../i18n';

/** A home folder can hold thousands of links: the rest are shown on request. */
export const MAX_LEFT_OUT_ROWS = 80;

interface NoticeProps { paths?: string[]; className?: string }

/** A text with the number of paths it is about, and the paths. */
function PathsNotice({ paths, className = '', text, tone, Icon }: NoticeProps & {
    text: string;
    tone: string;
    Icon: typeof Info;
}) {
    const t = useTranslation();
    const [showAll, setShowAll] = useState(false);
    if (!paths || paths.length === 0) return null;
    return (
        <div role="status" className={`rounded-md border p-2 text-xs ${tone} ${className}`}>
            <p className="flex items-start gap-1.5">
                <Icon size={13} className="mt-0.5 shrink-0" />
                <span>{text}</span>
            </p>
            <ul className="mt-1.5 max-h-24 overflow-y-auto break-all font-mono text-[11px]">
                {paths.slice(0, MAX_LEFT_OUT_ROWS).map(path => <li key={path}>{path}</li>)}
                {/* One text for all the rest: thousands of rows would freeze the window. */}
                {showAll && paths.length > MAX_LEFT_OUT_ROWS && (
                    <li className="whitespace-pre-wrap">{paths.slice(MAX_LEFT_OUT_ROWS).join('\n')}</li>
                )}
            </ul>
            {paths.length > MAX_LEFT_OUT_ROWS && (
                <button type="button" onClick={() => setShowAll(shown => !shown)} aria-expanded={showAll} className="mt-1 underline">
                    {showAll ? t('ai.showLess') : `${t('ai.showMore')} (+${paths.length - MAX_LEFT_OUT_ROWS})`}
                </button>
            )}
        </div>
    );
}

/**
 * Names what a sync or a compare left out (links, paths it could not read).
 * No row covers them, so without this an empty list of differences would read
 * as two identical sides.
 */
export function LeftOutNotice(props: NoticeProps) {
    const t = useTranslation();
    return <PathsNotice {...props} text={t('syncPanel.leftOut', { count: props.paths?.length ?? 0 })} Icon={AlertTriangle}
        tone="border-amber-300 bg-amber-50 text-amber-900 dark:border-amber-700 dark:bg-amber-900/20 dark:text-amber-200" />;
}

/**
 * Names the folders where AeroCloud keeps earlier versions. No sync copies
 * them, so a copy kept as a backup would seem to hold them. Nothing is missing
 * from the comparison: this informs, it does not warn.
 */
export function SavedVersionsNotice(props: NoticeProps) {
    const t = useTranslation();
    return <PathsNotice {...props} text={t('syncPanel.savedVersions', { count: props.paths?.length ?? 0 })} Icon={Info}
        tone="border-blue-200 bg-blue-50 text-blue-900 dark:border-blue-800 dark:bg-blue-900/30 dark:text-blue-100" />;
}
