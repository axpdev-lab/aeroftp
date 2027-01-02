/**
 * VersionBrowser: Browse and restore archived file versions from .aeroversions/
 */
import React, { useState, useEffect, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { History, RotateCcw, Trash2, HardDrive, Loader2, X } from 'lucide-react';
import { useTranslation } from '../../i18n';
import { useGuardedClose } from '../../hooks/useGuardedClose';
import { GuardedCloseConfirm } from '../GuardedCloseConfirm';
import { type CleanupStats, notDeleted, VersionsCleanupQuestion } from './VersionsCleanupQuestion';

interface VersionEntry {
    archive_path: string;
    original_relative: string;
    archived_at: string;
    size: number;
}

/** A folder whose versions can be browsed: a pair, on or off. */
interface VersionsFolder {
    /** The pair, also after a change of its folders. `null`: the main configuration, which is then the only one. */
    id: string | null;
    /** The pair as it is now. */
    scope: string;
    folder: string;
    remote: string;
}

interface VersionBrowserProps {
    /** File to show versions for (relative path), or null for overview */
    filePath?: string;
    /** The pair whose versions are shown first. */
    initialScope?: string;
    /** Everything is read again when this changes. */
    refreshKey?: unknown;
    /** Close handler for modal mode */
    onClose?: () => void;
}

const keyOf = ({ id }: VersionsFolder): string => id ?? 'main';

const messageOf = (e: unknown): string => e instanceof Error ? e.message : String(e);

function formatSize(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export const VersionBrowser: React.FC<VersionBrowserProps> = ({ filePath, initialScope, refreshKey, onClose }) => {
    const t = useTranslation();
    // The folders, and the one in view: none once that one is gone, so that the
    // buttons never move to another folder by themselves.
    const [view, setView] = useState<{ folders: VersionsFolder[]; shown?: VersionsFolder } | null>(null);
    const [unread, setUnread] = useState<string | null>(null);
    // Counts the changes made to the versions here: what shows them reads again.
    const [changes, setChanges] = useState(0);
    // Restores and cleanups can overlap: the guard counts every pending
    // request, so the first one to finish cannot drop it while another runs.
    const [pendingOps, setPendingOps] = useState(0);
    // A cleanup or restore already sent goes on after a close: in modal mode the backdrop is inert while it runs (Discussion #1527).
    const guarded = useGuardedClose({ guard: pendingOps > 0 ? 'busy' : null, onClose: onClose ?? (() => {}) });

    const countPending = useCallback((change: 1 | -1) => setPendingOps(c => c + change), []);
    const countChange = useCallback(() => setChanges(c => c + 1), []);

    useEffect(() => {
        let gone = false;
        invoke<VersionsFolder[]>('list_versions_folders').then(
            found => {
                if (gone) return;
                setUnread(null);
                // By id: a sync can place the remote folder, which changes the scope.
                setView(last => ({
                    folders: found,
                    shown: last ? found.find(one => one.id === last.shown?.id)
                        : initialScope ? found.find(one => one.scope === initialScope) : found[0],
                }));
            },
            e => { if (!gone) setUnread(messageOf(e)); },
        );
        return () => { gone = true; };
    }, [refreshKey, initialScope]);

    const { folders = [], shown } = view ?? {};
    const round = `${refreshKey} ${changes}`;

    const content = (
        <div className="space-y-3">
            <div className="flex items-center gap-2 pr-6 text-sm font-medium">
                <History size={16} className="text-cyan-500" />
                {t('cloud.versionHistory')}
            </div>
            {folders.length === 1 && shown && <p className="text-xs text-gray-500 dark:text-gray-400 break-words">{shown.folder}</p>}
            {folders.length > (shown ? 1 : 0) && (
                <select
                    aria-label={t('cloud.localFolder')}
                    value={shown ? keyOf(shown) : ''}
                    // What was sent for this folder ends in its own view.
                    disabled={pendingOps > 0}
                    onChange={e => setView({ folders, shown: folders.find(one => keyOf(one) === e.target.value) })}
                    className="w-full px-2 py-1 text-sm rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 disabled:opacity-50"
                >
                    {!shown && <option value="" disabled />}
                    {folders.map(one => <option key={keyOf(one)} value={keyOf(one)}>{`${one.folder} ↔ ${one.remote}`}</option>)}
                </select>
            )}
            {/* The cleanup that waits for a yes is of whole folders, not of one file. */}
            {!filePath && <VersionsCleanupQuestion refreshKey={round} onPending={countPending} onChanged={countChange} />}
            {unread && <p role="alert" className="text-xs text-red-600 dark:text-red-400 break-words">{unread}</p>}
            {/* A pair moved to another folder is as another pair: its versions are others. */}
            {shown && <FolderVersions key={`${keyOf(shown)} ${shown.folder} ${filePath}`} scope={shown.scope} filePath={filePath} round={round} onPending={countPending} onChanged={countChange} />}
            {view && folders.length === 0 && <p className="text-xs text-gray-500 text-center py-4">{t('cloud.noVersions')}</p>}
        </div>
    );
    if (!onClose) return content;

    return (
        <div className="fixed inset-0 z-50 flex items-center justify-center">
            <div className="absolute inset-0 bg-black/50" onClick={guarded.requestBackdropClose} />
            <div className="relative bg-white dark:bg-gray-800 rounded-lg shadow-2xl w-full max-w-lg max-h-[80vh] overflow-y-auto p-4">
                <button onClick={guarded.requestClose} className="absolute top-3 right-3 text-gray-400 hover:text-gray-200"><X size={16} /></button>
                {content}
            </div>
            {guarded.confirmOpen && guarded.confirmKind && (
                <GuardedCloseConfirm kind={guarded.confirmKind} canAbort={guarded.canAbort} onKeep={guarded.cancelConfirm} onConfirm={guarded.confirmAndClose} />
            )}
        </div>
    );
};

/** The versions of one pair. Another one gets its own, with nothing of this one left. */
const FolderVersions: React.FC<{
    scope: string;
    filePath?: string;
    /** The versions are read again when this changes. */
    round: string;
    onPending: (change: 1 | -1) => void;
    onChanged: () => void;
}> = ({ scope, filePath, round, onPending, onChanged }) => {
    const [versions, setVersions] = useState<VersionEntry[] | null>(null);
    const [listError, setListError] = useState<string | null>(null);
    const [diskUsage, setDiskUsage] = useState<number>(0);
    const [cleanupResult, setCleanupResult] = useState<CleanupStats | null>(null);
    const [cleanupError, setCleanupError] = useState<string | null>(null);
    // Why the last restore of each file failed: the file is still the one that was there.
    const [restoreErrors, setRestoreErrors] = useState<ReadonlyMap<string, string>>(new Map());

    useEffect(() => {
        let gone = false;
        const list = filePath
            ? invoke<VersionEntry[]>('list_file_versions', { scope, relativePath: filePath })
            : invoke<VersionEntry[]>('list_all_file_versions', { scope });
        list.then(
            found => { if (!gone) { setVersions(found); setListError(null); } },
            e => { if (!gone) setListError(messageOf(e)); },
        );
        invoke<number>('versions_disk_usage', { scope }).then(
            usage => { if (!gone) setDiskUsage(usage); },
            e => console.error('Failed to read how much the versions take:', e),
        );
        return () => { gone = true; };
    }, [scope, filePath, round]);

    const handleRestore = async (version: VersionEntry) => {
        onPending(1);
        // A failure stays in view until its own file is restored or tried again.
        const clearOwnFailure = () =>
            setRestoreErrors(failed => new Map([...failed].filter(([file]) => file !== version.original_relative)));
        clearOwnFailure();
        try {
            await invoke('restore_file_version', {
                scope,
                archivePath: version.archive_path,
                originalRelative: version.original_relative,
            });
            // Again: an earlier restore of it can have failed since this one began.
            clearOwnFailure();
            onChanged();
        } catch (e) {
            setRestoreErrors(failed => new Map(failed).set(version.original_relative, messageOf(e)));
        } finally {
            onPending(-1);
        }
    };

    const handleCleanup = async () => {
        onPending(1);
        setCleanupError(null);
        try {
            const stats = await invoke<CleanupStats>('cleanup_versions', { scope });
            setCleanupResult(stats);
            setCleanupError(notDeleted(stats));
            onChanged();
        } catch (e) {
            setCleanupError(messageOf(e));
        } finally {
            onPending(-1);
        }
    };

    return <VersionBrowserContent filePath={filePath} diskUsage={diskUsage} versions={versions} listError={listError} cleanupResult={cleanupResult} cleanupError={cleanupError} restoreErrors={restoreErrors} onRestore={handleRestore} onCleanup={handleCleanup} />;
};

function VersionBrowserContent({ filePath, diskUsage, versions, listError, cleanupResult, cleanupError, restoreErrors, onRestore, onCleanup }: {
    filePath?: string; diskUsage: number; versions: VersionEntry[] | null; listError: string | null;
    cleanupResult: CleanupStats | null; cleanupError: string | null; restoreErrors: ReadonlyMap<string, string>; onRestore: (v: VersionEntry) => void; onCleanup: () => void;
}) {
    const t = useTranslation();
    return (
        <div className="space-y-3">
            <div className="flex items-center justify-end gap-2 text-xs text-gray-400">
                <HardDrive size={12} />
                {formatSize(diskUsage)}
            </div>

            {filePath && (
                <div className="text-xs text-gray-400 bg-gray-900/30 px-2 py-1 rounded">
                    {filePath}
                </div>
            )}

            {listError ? (
                <p role="alert" className="text-xs text-red-600 dark:text-red-400 break-words">{listError}</p>
            ) : !versions ? (
                <div className="flex items-center justify-center py-4 text-gray-400">
                    <Loader2 size={16} className="animate-spin mr-2" />
                    {t('common.loading') || 'Loading...'}
                </div>
            ) : versions.length === 0 ? (
                <p className="text-xs text-gray-500 text-center py-4">
                    {t('cloud.noVersions')}
                </p>
            ) : (
                <div className="max-h-[200px] overflow-y-auto space-y-1">
                    {versions.map((v, i) => (
                        <div key={i} className="flex items-center justify-between px-2 py-1.5 rounded hover:bg-white/5 text-xs">
                            <div className="flex-1 min-w-0 truncate">
                                {!filePath && <span className="text-gray-200 mr-2" title={v.original_relative}>{v.original_relative.split('/').pop()}</span>}
                                <span className="text-gray-400">{v.archived_at}</span>
                                <span className="text-gray-500 ml-2">{formatSize(v.size)}</span>
                            </div>
                            <button
                                onClick={() => onRestore(v)}
                                className="ml-2 p-1 hover:bg-cyan-500/20 rounded text-cyan-400"
                                title={t('cloud.restoreVersion')}
                            >
                                <RotateCcw size={13} />
                            </button>
                        </div>
                    ))}
                </div>
            )}

            {restoreErrors.size > 0 && (
                <div role="alert" className="max-h-[120px] overflow-y-auto space-y-1 text-xs text-red-600 dark:text-red-400 bg-red-500/10 px-2 py-1 rounded break-words">
                    {[...restoreErrors].map(([file, reason]) => (
                        <div key={file}>{t('syncPanel.rollbackRestoreFailed', { error: `${file}: ${reason}` })}</div>
                    ))}
                </div>
            )}

            <div className="flex justify-end pt-1 border-t border-gray-700">
                <button
                    onClick={onCleanup}
                    className="flex items-center gap-1 px-2 py-1 text-xs text-gray-400 hover:text-red-400 hover:bg-red-500/10 rounded transition-colors"
                >
                    <Trash2 size={12} />
                    {t('cloud.cleanupVersions')}
                </button>
            </div>

            {cleanupResult && cleanupResult.deleted_count > 0 && (
                <div className="text-xs text-green-400 bg-green-500/10 px-2 py-1 rounded">
                    {t('cloud.cleanupDone')}: {t('cloud.cleanupSummary', { count: cleanupResult.deleted_count, size: formatSize(cleanupResult.freed_bytes) })}
                </div>
            )}
            {cleanupError && (
                <p role="alert" className="text-xs text-red-600 dark:text-red-400 break-words">{t('cloud.versionsCleanupFailed', { error: cleanupError })}</p>
            )}
        </div>
    );
};
