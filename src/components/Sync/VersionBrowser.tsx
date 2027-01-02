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

interface VersionBrowserProps {
    /** File to show versions for (relative path), or null for overview */
    filePath?: string;
    /** Close handler for modal mode */
    onClose?: () => void;
}

function formatSize(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export const VersionBrowser: React.FC<VersionBrowserProps> = ({ filePath, onClose }) => {
    const [versions, setVersions] = useState<VersionEntry[]>([]);
    const [loading, setLoading] = useState(false);
    const [diskUsage, setDiskUsage] = useState<number>(0);
    const [cleanupResult, setCleanupResult] = useState<CleanupStats | null>(null);
    const [cleanupError, setCleanupError] = useState<string | null>(null);
    // Why the last restore of each file failed: the file is still the one that was there.
    const [restoreErrors, setRestoreErrors] = useState<ReadonlyMap<string, string>>(new Map());
    // Restores and cleanups can overlap: the guard counts every pending
    // request, so the first one to finish cannot drop it while another runs.
    const [pendingOps, setPendingOps] = useState(0);
    // A cleanup or restore already sent goes on after a close: in modal mode the backdrop is inert while it runs (Discussion #1527).
    const guarded = useGuardedClose({ guard: pendingOps > 0 ? 'busy' : null, onClose: onClose ?? (() => {}) });

    const countPending = useCallback((change: 1 | -1) => setPendingOps(c => c + change), []);

    const loadVersions = useCallback(async () => {
        setLoading(true);
        try {
            let result: VersionEntry[];
            if (filePath) {
                result = await invoke<VersionEntry[]>('list_file_versions', {
                    relativePath: filePath,
                });
            } else {
                // Browse all versions across all files
                result = await invoke<VersionEntry[]>('list_all_file_versions');
            }
            setVersions(result);
        } catch (e) {
            console.error('Failed to load versions:', e);
        } finally {
            setLoading(false);
        }
    }, [filePath]);

    const loadDiskUsage = useCallback(async () => {
        try {
            const usage = await invoke<number>('versions_disk_usage');
            setDiskUsage(usage);
        } catch {
            // ignore
        }
    }, []);

    useEffect(() => {
        loadVersions();
        loadDiskUsage();
    }, [loadVersions, loadDiskUsage]);

    const handleRestore = async (version: VersionEntry) => {
        setPendingOps(c => c + 1);
        // A failure stays in view until its own file is restored or tried again.
        const clearOwnFailure = () =>
            setRestoreErrors(failed => new Map([...failed].filter(([file]) => file !== version.original_relative)));
        clearOwnFailure();
        try {
            await invoke('restore_file_version', {
                archivePath: version.archive_path,
                originalRelative: version.original_relative,
            });
            // Again: an earlier restore of it can have failed since this one began.
            clearOwnFailure();
            loadVersions();
        } catch (e) {
            const reason = e instanceof Error ? e.message : String(e);
            setRestoreErrors(failed => new Map(failed).set(version.original_relative, reason));
        } finally {
            setPendingOps(c => c - 1);
        }
    };

    const handleCleanup = async () => {
        setPendingOps(c => c + 1);
        setCleanupError(null);
        try {
            const stats = await invoke<CleanupStats>('cleanup_versions');
            setCleanupResult(stats);
            setCleanupError(notDeleted(stats));
            loadDiskUsage();
            loadVersions();
        } catch (e) {
            setCleanupError(e instanceof Error ? e.message : String(e));
        } finally {
            setPendingOps(c => c - 1);
        }
    };

    // The cleanup that waits for a yes is of whole folders, not of one file.
    const question = !filePath && (
        <VersionsCleanupQuestion
            refreshKey={cleanupResult}
            onPending={countPending}
            onChanged={() => { loadDiskUsage(); loadVersions(); }}
        />
    );

    if (onClose) {
        return (
            <div className="fixed inset-0 z-50 flex items-center justify-center">
                <div className="absolute inset-0 bg-black/50" onClick={guarded.requestBackdropClose} />
                <div className="relative bg-white dark:bg-gray-800 rounded-lg shadow-2xl w-full max-w-lg max-h-[80vh] overflow-y-auto p-4">
                    <button onClick={guarded.requestClose} className="absolute top-3 right-3 text-gray-400 hover:text-gray-200"><X size={16} /></button>
                    <VersionBrowserContent question={question} filePath={filePath} diskUsage={diskUsage} versions={versions} loading={loading} cleanupResult={cleanupResult} cleanupError={cleanupError} restoreErrors={restoreErrors} onRestore={handleRestore} onCleanup={handleCleanup} loadVersions={loadVersions} />
                </div>
                {guarded.confirmOpen && guarded.confirmKind && (
                  <GuardedCloseConfirm kind={guarded.confirmKind} canAbort={guarded.canAbort} onKeep={guarded.cancelConfirm} onConfirm={guarded.confirmAndClose} />
                )}
            </div>
        );
    }

    return (
        <VersionBrowserContent question={question} filePath={filePath} diskUsage={diskUsage} versions={versions} loading={loading} cleanupResult={cleanupResult} cleanupError={cleanupError} restoreErrors={restoreErrors} onRestore={handleRestore} onCleanup={handleCleanup} loadVersions={loadVersions} />
    );
};

function VersionBrowserContent({ question, filePath, diskUsage, versions, loading, cleanupResult, cleanupError, restoreErrors, onRestore, onCleanup, loadVersions }: {
    question: React.ReactNode; filePath?: string; diskUsage: number; versions: VersionEntry[]; loading: boolean;
    cleanupResult: CleanupStats | null; cleanupError: string | null; restoreErrors: ReadonlyMap<string, string>; onRestore: (v: VersionEntry) => void; onCleanup: () => void; loadVersions: () => void;
}) {
    const t = useTranslation();
    return (
        <div className="space-y-3">
            <div className="flex items-center justify-between pr-6">
                <div className="flex items-center gap-2 text-sm font-medium">
                    <History size={16} className="text-cyan-500" />
                    {t('cloud.versionHistory')}
                </div>
                <div className="flex items-center gap-2 text-xs text-gray-400">
                    <HardDrive size={12} />
                    {formatSize(diskUsage)}
                </div>
            </div>

            {filePath && (
                <div className="text-xs text-gray-400 bg-gray-900/30 px-2 py-1 rounded">
                    {filePath}
                </div>
            )}

            {question}

            {loading ? (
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
