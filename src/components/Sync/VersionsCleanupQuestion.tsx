/**
 * VersionsCleanupQuestion: the old versions that wait for a yes before AeroCloud
 * deletes them, by folder (`cloud_versions_cleanup` in Rust). Renders nothing
 * where there is nothing to ask or to say. The versions window also names the
 * folders that could not be counted.
 */
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AlertTriangle, Trash2 } from 'lucide-react';
import { useTranslation } from '../../i18n';
import type { CloudVersioningStrategy } from '../../types';
import { formatSize } from '../../utils/formatters';

interface Waiting {
    count: number;
    bytes: number;
    code: string;
    as_of: string;
}

interface CleanupState {
    scope: string;
    folder: string;
    rule: CloudVersioningStrategy;
    automatic: boolean;
    not_now: boolean;
    waiting: Waiting | null;
    /** Why the versions could not be counted. */
    error?: string;
    /** What the last automatic cleanup could not delete, and why. */
    failed?: string;
}

export interface CleanupStats {
    deleted_count: number;
    freed_bytes: number;
    failed_count: number;
    error: string | null;
}

/** How many versions could not be deleted, and why, for `cloud.versionsCleanupFailed`. */
export const notDeleted = (stats: CleanupStats): string | null =>
    stats.failed_count > 0 ? `${stats.failed_count} (${stats.error ?? ''})` : null;

interface VersionsCleanupQuestionProps {
    /** Opens the versions window on the folder of `scope`. Where it is given, "Not now" hides the question and a folder that could not be counted is not named. */
    onShowVersions?: (scope: string) => void;
    /** Versions were deleted, or are not the ones that were shown. */
    onChanged?: () => void;
    /** A request was sent (+1) or ended (-1). */
    onPending?: (change: 1 | -1) => void;
    /** Asked again when this changes. */
    refreshKey?: unknown;
}

export const VersionsCleanupQuestion: React.FC<VersionsCleanupQuestionProps> = ({ onShowVersions, onChanged, onPending, refreshKey }) => {
    const t = useTranslation();
    const [states, setStates] = useState<CleanupState[]>([]);
    const [busy, setBusy] = useState(false);
    const [notice, setNotice] = useState<string | null>(null);
    const [unread, setUnread] = useState<string | null>(null);

    // How many answers were given: a count asked for before one is out of date.
    const answers = useRef(0);

    useEffect(() => {
        let gone = false;
        const read = async () => {
            for (;;) {
                const before = answers.current;
                const found = await invoke<CleanupState[]>('get_versions_cleanup');
                if (gone) return;
                if (before !== answers.current) continue;
                if (Array.isArray(found)) setStates(found);
                setUnread(null);
                return;
            }
        };
        read().catch(e => {
            console.error('Failed to count the old versions:', e);
            if (!gone) setUnread(e instanceof Error ? e.message : String(e));
        });
        return () => { gone = true; };
    }, [refreshKey]);

    const replace = (state: CleanupState) => {
        answers.current += 1;
        setStates(all => all.map(one => one.scope === state.scope ? state : one));
    };

    const send = useCallback(async (request: () => Promise<void>) => {
        setBusy(true);
        setNotice(null);
        onPending?.(1);
        try {
            await request();
        } catch (e) {
            setNotice(t('cloud.versionsCleanupFailed', { error: e instanceof Error ? e.message : String(e) }));
        } finally {
            setBusy(false);
            onPending?.(-1);
        }
    }, [onPending, t]);

    const confirm = (state: CleanupState) => send(async () => {
        const done = await invoke<{ deleted: CleanupStats | null; state: CleanupState }>('confirm_versions_cleanup', { scope: state.scope, shown: state.waiting });
        replace(done.state);
        onChanged?.();
        if (!done.deleted) {
            setNotice(t('cloud.versionsCleanupChanged'));
            return;
        }
        const error = notDeleted(done.deleted);
        if (error) setNotice(t('cloud.versionsCleanupFailed', { error: `${state.folder}: ${error}` }));
    });

    const notNow = (state: CleanupState) => send(async () => {
        replace(await invoke<CleanupState>('postpone_versions_cleanup', { scope: state.scope }));
    });

    const describe = ({ folder, rule }: CleanupState, { count, bytes }: Waiting): string => {
        const found = { folder, count, size: formatSize(bytes) };
        switch (rule.type) {
            case 'simple':
                return t('cloud.versionsCleanupCopies', { ...found, copies: rule.max_copies ?? 5 });
            case 'staggered':
                return t('cloud.versionsCleanupStaggered', found);
            default:
                return t('cloud.versionsCleanupAge', { ...found, days: rule.max_age_days ?? 30 });
        }
    };

    const asked = states.filter(state => state.waiting && !(onShowVersions && state.not_now));
    const notCounted = onShowVersions ? [] : states.filter(state => state.error);
    const failed = states.filter(state => state.failed && !notCounted.includes(state));
    // Counted again after a yes, a folder says by itself what was not deleted.
    const alerts = [...new Set([
        ...failed.map(({ folder, failed: why }) => t('cloud.versionsCleanupFailed', { error: `${folder}: ${why}` })),
        ...(unread ? [`${t('cloud.cleanupVersions')}: ${unread}`] : []),
        ...(notice ? [notice] : []),
    ])];
    if (asked.length === 0 && notCounted.length === 0 && alerts.length === 0) return null;

    return (
        <div className="mb-4 space-y-2">
            {asked.map(state => (
                <div key={state.scope} role="group" aria-label={t('cloud.cleanupVersions')} className="p-3 rounded-lg bg-orange-50 dark:bg-orange-900/20 border border-orange-200 dark:border-orange-700 text-sm text-orange-800 dark:text-orange-200 space-y-2">
                    <div className="flex items-start gap-2">
                        <AlertTriangle size={16} className="mt-0.5 shrink-0" />
                        <div className="min-w-0 break-words">
                            <p>{describe(state, state.waiting!)}</p>
                            <p>{t('cloud.versionsCleanupAsk')}</p>
                        </div>
                    </div>
                    <div className="flex flex-wrap justify-end gap-2 text-xs font-medium">
                        {onShowVersions && (
                            <button onClick={() => onShowVersions(state.scope)} className="px-3 py-1 rounded hover:bg-orange-100 dark:hover:bg-orange-900/40">{t('cloud.browseVersions')}</button>
                        )}
                        {!state.not_now && (
                            <button onClick={() => notNow(state)} disabled={busy} className="px-3 py-1 rounded bg-gray-200 dark:bg-gray-700 text-gray-800 dark:text-gray-200 hover:bg-gray-300 dark:hover:bg-gray-600 disabled:opacity-50">{t('cloud.versionsCleanupNotNow')}</button>
                        )}
                        <button onClick={() => confirm(state)} disabled={busy} className="flex items-center gap-1 px-3 py-1 rounded bg-red-600 text-white hover:bg-red-700 disabled:opacity-50">
                            <Trash2 size={12} /> {t('cloud.versionsCleanupDelete')}
                        </button>
                    </div>
                </div>
            ))}
            {notCounted.map(({ scope, folder, error }) => (
                <p key={scope} className="text-xs text-red-600 dark:text-red-400 break-words">{t('cloud.versionsNotCounted', { folder, error: error ?? '' })}</p>
            ))}
            {alerts.map(text => <p key={text} role="alert" className="text-xs text-red-600 dark:text-red-400 break-words">{text}</p>)}
        </div>
    );
};
