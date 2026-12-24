// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useState, useEffect, useRef } from 'react';
import { Globe, HardDrive, Wifi, WifiOff, Code, FolderSync, Cloud, ArrowUpDown, ScrollText, Download, Bug, FolderOpen, Bot, AlertTriangle, ShieldCheck, Loader2, Calculator, X, Info } from 'lucide-react';
import { useTranslation, useI18n } from '../i18n';
import { AVAILABLE_LANGUAGES } from '../i18n/types';
import { AeroShareStatusButton } from './AeroShareStatusButton';
import { useStatusBarFit } from './useStatusBarFit';
import { formatBytes } from '../utils/formatters';
import { quotaChipLabel } from '../utils/quotaChipLabel';
import {
    getStorageTone,
    TONE_BG_CLASS,
    TONE_TEXT_CLASS,
    useStorageThresholds,
} from '../hooks/useStorageThresholds';
import type { UpdateInfo } from '../hooks/useAutoUpdate';

type AIStatus = 'idle' | 'streaming' | 'tool-execution' | 'error';

interface StorageQuota {
    used: number;
    total: number;
    free: number;
    /** Files counted by the last explicit scan (item 4b), shown next to the
     *  byte figure so the user can sanity-check the result. */
    files?: number;
}

interface StatusBarProps {
    isConnected: boolean;
    serverInfo?: string;
    gitHubStatus?: React.ReactNode;
    remotePath?: string;
    localPath?: string;
    remoteFileCount?: number;
    localFileCount?: number;
    activePanel: 'remote' | 'local';
    activeLocalPanelId?: 'local' | 'local2';
    dualLocalPanel?: boolean;
    /** True while the IntroHub (My Servers / Add Service) is the foreground
     *  view. There is no file panel behind it - AeroFile and the hub are
     *  mutually exclusive - so the path and the item counts describe nothing
     *  the user is looking at and are suppressed. */
    hubVisible?: boolean;
    devToolsOpen?: boolean;
    cloudEnabled?: boolean;
    cloudPaused?: boolean;
    cloudSyncing?: boolean;
    /** Paused or disabled, with the running transfers still ending. */
    cloudStopping?: boolean;
    transferQueueActive?: boolean;
    transferQueueCount?: number;
    transferToastActive?: boolean;
    showActivityLog?: boolean;
    activityLogCount?: number;
    updateAvailable?: UpdateInfo | null;
    aeroFileActive?: boolean;
    aeroAgentOpen?: boolean;
    debugMode?: boolean;
    storageQuota?: StorageQuota | null;
    connectionSecurity?: 'secure' | 'warning' | 'insecure';
    secureProtocol?: string;
    swapPanels?: boolean;
    onToggleAeroFile?: () => void;
    onToggleAeroAgent?: () => void;
    onToggleDebug?: () => void;
    onToggleDevTools?: () => void;
    onToggleSync?: () => void;
    onToggleCloud?: () => void;
    onToggleTransferQueue?: () => void;
    onReopenTransferToast?: () => void;
    onToggleActivityLog?: () => void;
    onShowUpdateToast?: () => void;
    // Item 4b: explicit "used storage" scan for no-quota backends.
    onScanUsed?: () => void;
    onCancelUsedScan?: () => void;
    usedScanStatus?: { running: boolean; files: number; bytes: number } | null;
    /** What the used-storage figure does not cover, shown as an info icon next
     *  to it. The Filen Desktop presets cannot report the account total (#958). */
    usedScanNote?: string;
    /** Opens Settings on Appearance > Interface, where the language list is.
     *  Without a caller the chip is not rendered at all. */
    onOpenLanguageSettings?: () => void;
}

export const StatusBar: React.FC<StatusBarProps> = ({
    isConnected,
    serverInfo,
    gitHubStatus,
    remotePath,
    localPath,
    remoteFileCount = 0,
    localFileCount = 0,
    activePanel,
    activeLocalPanelId = 'local',
    dualLocalPanel = false,
    hubVisible = false,
    devToolsOpen = false,
    cloudEnabled = false,
    cloudPaused = false,
    cloudSyncing = false,
    cloudStopping = false,
    transferQueueActive = false,
    transferQueueCount = 0,
    transferToastActive = false,
    showActivityLog = true,
    activityLogCount = 0,
    updateAvailable,
    aeroFileActive = false,
    aeroAgentOpen = false,
    debugMode = false,
    storageQuota,
    onOpenLanguageSettings,
    onToggleAeroFile,
    onToggleAeroAgent,
    onToggleDebug,
    onToggleDevTools,
    onToggleSync,
    onToggleCloud,
    onToggleTransferQueue,
    onReopenTransferToast,
    onToggleActivityLog,
    onShowUpdateToast,
    connectionSecurity,
    secureProtocol,
    swapPanels = false,
    onScanUsed,
    onCancelUsedScan,
    usedScanStatus,
    usedScanNote,
}) => {
    const t = useTranslation();
    // The used-storage chip is on screen while a scan runs or a figure exists;
    // the note describes that figure, so it is shown only alongside it.
    const storageFigureShown = !!usedScanStatus?.running
        || (!!storageQuota && (storageQuota.total > 0 || storageQuota.used > 0));
    const { language } = useI18n();
    // Name for the language chip. `common.language` already exists in all 47
    // locale files, so this stays a chip that adds no key, and the fallback
    // matters more than it looks: an aria-label that is undefined for an
    // unknown code leaves the button named by its own text, and nobody tests
    // the rare case in which a label goes missing.
    const languageNativeName = AVAILABLE_LANGUAGES.find(l => l.code === language)?.nativeName;
    const languageLabel = `${t('common.language')}: ${languageNativeName ?? language.toUpperCase()}`;
    const { thresholds: quotaThresholds } = useStorageThresholds();
    const [aiStatus, setAiStatus] = useState<AIStatus>('idle');
    const barRef = useRef<HTMLDivElement>(null);
    const leftRef = useRef<HTMLDivElement>(null);
    const rightRef = useRef<HTMLDivElement>(null);
    useStatusBarFit(barRef, leftRef, rightRef);

    useEffect(() => {
        const handler = (e: Event) => {
            setAiStatus((e as CustomEvent<AIStatus>).detail);
        };
        window.addEventListener('ai-status-changed', handler);
        return () => window.removeEventListener('ai-status-changed', handler);
    }, []);

    return (
        <div ref={barRef} role="status" aria-label={t('statusBar.ariaLabel')} className="h-7 bg-gray-100 dark:bg-gray-800 border-t border-gray-200 dark:border-gray-700 px-4 flex items-center justify-between text-xs text-gray-600 dark:text-gray-400 select-none shrink-0 overflow-hidden">
            {/* Left: Connection Status */}
            {/* The left cluster clips its own content: whatever does not fit
                is cut here, never drawn under the right cluster. The path
                gives way first, then the right labels (useStatusBarFit), then
                the server name down to a minimum; the badges keep their
                width. */}
            <div ref={leftRef} className="flex items-center gap-4 min-w-0 flex-1 overflow-hidden">
                {/* A live session stays visible from anywhere, including the
                    hub: it is the one piece of state you can act on while
                    looking at My Servers. "Not connected" on the hub is not
                    state, it is the page restating itself, so it is dropped
                    there and kept everywhere a file panel exists. */}
                {(isConnected || !hubVisible) && (
                    <div className="flex items-center gap-1.5 min-w-0">
                        {isConnected ? (
                            <>
                                <div className="w-2 h-2 rounded-full bg-green-500 animate-pulse shrink-0" />
                                <Wifi size={12} className="text-green-500 shrink-0" />
                                <span className="font-medium text-green-600 dark:text-green-400 truncate max-w-[200px]" title={serverInfo || undefined} data-statusbar-name>
                                    {serverInfo || t('statusBar.connected')}
                                </span>
                            </>
                        ) : (
                            <>
                                <div className="w-2 h-2 rounded-full bg-gray-400 shrink-0" />
                                <WifiOff size={12} className="text-gray-400 shrink-0" />
                                <span className="text-gray-500 truncate" data-statusbar-name>{t('statusBar.notConnected')}</span>
                            </>
                        )}
                    </div>
                )}

                {/* Connection Security Badges */}
                {isConnected && connectionSecurity === 'insecure' && (
                    <div className="flex items-center shrink-0 px-1.5 py-0.5 rounded bg-red-100 dark:bg-red-900/40 text-red-600 dark:text-red-400 cursor-default"
                        title={t('statusBar.insecureConnectionUnencrypted')}
                    >
                        <AlertTriangle size={13} />
                    </div>
                )}

                {isConnected && connectionSecurity === 'warning' && (
                    <div className="flex items-center shrink-0 px-1.5 py-0.5 rounded bg-amber-100 dark:bg-amber-900/40 text-amber-700 dark:text-amber-400 cursor-default"
                        title={t('statusBar.insecureConnectionTitle')}
                    >
                        <AlertTriangle size={13} />
                    </div>
                )}

                {isConnected && connectionSecurity === 'secure' && secureProtocol && (
                    <div className="flex items-center gap-1 shrink-0 px-2 py-0.5 rounded bg-green-100 dark:bg-green-900/40 text-green-700 dark:text-green-400 cursor-default"
                        title={t('statusBar.secureConnectionTitle', { protocol: secureProtocol })}
                    >
                        <ShieldCheck size={12} />
                        <span className="font-medium text-[11px]">{secureProtocol}</span>
                    </div>
                )}

                {isConnected && gitHubStatus && <div className="flex items-center shrink-0">{gitHubStatus}</div>}

                {/* Update Available Button */}
                {updateAvailable?.has_update && (
                    <button
                        onClick={onShowUpdateToast}
                        className="flex items-center gap-1.5 shrink-0 px-2.5 py-0.5 bg-gradient-to-r from-violet-500 to-purple-600 text-white rounded-full text-[11px] font-medium hover:from-violet-600 hover:to-purple-700 transition-all shadow-sm hover:shadow-md cursor-pointer"
                        title={`${t('statusBar.updateAvailable')}: AeroFTP v${updateAvailable.latest_version}`}
                    >
                        <Download size={11} />
                        <span>{t('statusBar.update')}</span>
                    </button>
                )}

                {/* Separator */}
                {!hubVisible && <div className="w-px h-4 shrink-0 bg-gray-300 dark:bg-gray-600" />}

                {/* Current Path. Suppressed on the hub, where no file panel is
                    mounted behind it and the value is a leftover from the last
                    view rather than a description of this one. */}
                {!hubVisible && (
                <div className="flex items-center gap-1.5 min-w-0 truncate" data-statusbar-path>
                    {activePanel === 'remote' ? (
                        <>
                            <Globe size={12} className="text-blue-500 shrink-0" />
                            <span className="truncate" title={remotePath}>
                                {isConnected ? (remotePath || '/') : '-'}
                            </span>
                        </>
                    ) : (
                        <>
                            <HardDrive size={12} className="text-amber-500 shrink-0" />
                            {dualLocalPanel && (
                                <span
                                    className={`inline-flex items-center justify-center w-5 h-4 rounded text-[10px] font-semibold shrink-0 ${activeLocalPanelId === 'local2'
                                        ? 'bg-amber-100 text-amber-700 dark:bg-amber-900/40 dark:text-amber-300'
                                        : 'bg-blue-100 text-blue-700 dark:bg-blue-900/40 dark:text-blue-300'
                                    }`}
                                    title={activeLocalPanelId === 'local2' ? t('aerofile.rightPanel') : t('aerofile.leftPanel')}
                                >
                                    {activeLocalPanelId === 'local2' ? 'R' : 'L'}
                                </span>
                            )}
                            <span className="truncate" title={localPath}>
                                {localPath || '~'}
                            </span>
                        </>
                    )}
                </div>
                )}
            </div>

            {/* Right: File Count + Sync + DevTools */}
            <div ref={rightRef} className="relative flex items-center gap-4 min-w-0 shrink overflow-hidden">
                {/* Storage Quota: shares thresholds + tone palette with the
                    MyServers card storage bar so the dual panel and the intro
                    hub stay visually consistent (emerald → amber → red). */}
                {isConnected && (() => {
                    // One chip for the figure and for the scan that refreshes
                    // it: while a scan runs the same chip shows the running
                    // used / total, a spinner and Cancel (#958). It used to
                    // freeze the old figure and add a second chip, "files ·
                    // bytes", that read as a fraction.
                    const running = !!usedScanStatus?.running;
                    const q = storageQuota;
                    const hasFigure = !!q && (q.total > 0 || q.used > 0);
                    if (!hasFigure && !running) return null;
                    const shown = hasFigure
                        ? q!
                        : { used: usedScanStatus?.bytes ?? 0, total: 0, files: usedScanStatus?.files ?? null };
                    const label = quotaChipLabel(shown, t('browser.files'), formatBytes);
                    const canScan = !!onScanUsed && !running;
                    const title = running
                        ? `${t('statusBar.usedScanRunning')} ${label}`
                        : shown.total > 0
                            ? label
                            : `${label} ${t('statusBar.usedNoCap')}`;
                    // The chip is a click target to force a fresh recursive
                    // scan (item 4b): a stale cached figure stayed stuck when
                    // the scan action only appeared with no value shown.
                    let bar: React.ReactNode;
                    let icon: React.ReactNode;
                    if (shown.total > 0) {
                        // Same thresholds and tones as the MyServers card bar
                        // (emerald, amber, red).
                        const { tone } = getStorageTone(shown.used, shown.total, quotaThresholds);
                        const pct = Math.min(100, (shown.used / shown.total) * 100);
                        bar = <div className={`h-full rounded-full transition-all ${TONE_BG_CLASS[tone]}`} style={{ width: `${pct}%` }} />;
                        icon = running
                            ? <Loader2 size={12} className="text-blue-500 animate-spin" />
                            : <HardDrive size={12} className={TONE_TEXT_CLASS[tone]} />;
                    } else {
                        bar = <div className="h-full w-full rounded-full bg-emerald-500/60" />;
                        icon = running
                            ? <Loader2 size={12} className="text-blue-500 animate-spin" />
                            : <HardDrive size={12} className="text-emerald-500" />;
                    }
                    return (
                        <div className="flex items-center gap-1.5" data-storage-chip={running ? 'scanning' : 'idle'}>
                            <button
                                type="button"
                                onClick={canScan ? onScanUsed : undefined}
                                className={`flex items-center gap-1.5 ${canScan ? 'cursor-pointer hover:opacity-80' : 'cursor-default'}`}
                                title={canScan ? `${title}. ${t('statusBar.usedScanHint')}` : title}
                            >
                                {icon}
                                <div className="w-20 h-1.5 bg-gray-300 dark:bg-gray-600 rounded-full overflow-hidden">
                                    {bar}
                                </div>
                                <span data-statusbar-label="status" className="text-[10px] tabular-nums">{label}</span>
                            </button>
                            {running && onCancelUsedScan && (
                                <button
                                    type="button"
                                    onClick={onCancelUsedScan}
                                    className="text-gray-400 hover:text-red-500"
                                    title={t('common.cancel')}
                                >
                                    <X size={11} />
                                </button>
                            )}
                        </div>
                    );
                })()}
                {isConnected && usedScanNote && storageFigureShown && (
                    <span
                        role="note"
                        tabIndex={0}
                        aria-label={usedScanNote}
                        title={usedScanNote}
                        className="flex items-center text-gray-400 dark:text-gray-500 rounded focus:outline-none focus-visible:ring-1 focus-visible:ring-blue-500"
                        data-used-scan-note
                    >
                        <Info size={12} aria-hidden="true" />
                    </span>
                )}
                {isConnected && onScanUsed && !usedScanStatus?.running
                    && (!storageQuota || (storageQuota.total <= 0 && storageQuota.used <= 0)) && (
                    <button
                        type="button"
                        onClick={onScanUsed}
                        className="flex items-center gap-1 text-[10px] text-gray-500 dark:text-gray-400 hover:text-blue-500 dark:hover:text-blue-400"
                        title={t('statusBar.usedScanHint')}
                    >
                        <Calculator size={12} />
                        <span data-statusbar-label="status">{t('statusBar.usedScanAction')}</span>
                    </button>
                )}

                {/* Item counts belong to the panels; on the hub there are none
                    to count, so the whole cluster goes with the path. */}
                {!hubVisible && (swapPanels ? (
                    <>
                        <div className="flex items-center gap-1.5">
                            <HardDrive size={12} className="text-amber-500" />
                            <span>{t('browser.itemCount', { count: localFileCount })}</span>
                        </div>
                        {isConnected && (
                            <div className="flex items-center gap-1.5">
                                <Globe size={12} className="text-blue-500" />
                                <span>{t('browser.itemCount', { count: remoteFileCount })}</span>
                            </div>
                        )}
                    </>
                ) : (
                    <>
                        {isConnected && (
                            <div className="flex items-center gap-1.5">
                                <Globe size={12} className="text-blue-500" />
                                <span>{t('browser.itemCount', { count: remoteFileCount })}</span>
                            </div>
                        )}
                        <div className="flex items-center gap-1.5">
                            <HardDrive size={12} className="text-amber-500" />
                            <span>{t('browser.itemCount', { count: localFileCount })}</span>
                        </div>
                    </>
                ))}

                {/* Separator */}
                <div className="w-px h-4 bg-gray-300 dark:bg-gray-600" />

                {/* Progress chip, first in the cluster (#364). This chip only
                    exists while a transfer runs, and the cluster is anchored to
                    the right edge, so anything placed after it gets pushed
                    sideways every time a transfer starts or ends. Leading the
                    cluster, it grows leftwards into empty space and the buttons
                    after it never move. It also puts it on the same side as the
                    window it reopens, which sits bottom-left. */}
                {onReopenTransferToast && transferToastActive && (
                    <button
                        onClick={onReopenTransferToast}
                        className="flex items-center gap-1 px-1.5 py-0.5 rounded bg-cyan-100 dark:bg-cyan-900/40 text-cyan-600 dark:text-cyan-400 transition-colors hover:bg-cyan-200 dark:hover:bg-cyan-900/60 shrink-0"
                        title={t('statusbar.showProgress')}
                    >
                        <Loader2 size={12} className="animate-spin" />
                        <span data-statusbar-label="status" className="text-[10px] font-medium">{t('transfer.progress')}</span>
                    </button>
                )}

                {/* Transfer Queue Toggle */}
                {onToggleTransferQueue && (
                    <button
                        onClick={onToggleTransferQueue}
                        className={`flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors ${transferQueueActive
                            ? 'bg-orange-100 dark:bg-orange-900/40 text-orange-600 dark:text-orange-400'
                            : 'hover:bg-gray-200 dark:hover:bg-gray-700'
                            }`}
                        title={t('statusbar.transferQueue')}
                    >
                        <ArrowUpDown size={12} className={transferQueueActive ? 'animate-pulse' : ''} />
                        <span data-statusbar-label="status">{t('statusbar.queue')}</span>
                        {transferQueueCount > 0 && (
                            <span className="px-1.5 py-0.5 text-[10px] font-medium bg-orange-500 text-white rounded-full min-w-[18px] text-center">
                                {transferQueueCount}
                            </span>
                        )}
                    </button>
                )}

                {/* Activity Log Toggle. Sits immediately after the Queue: those
                    two are the only buttons in this cluster that are not part
                    of the Aero family and the only two that carry a count
                    badge, so they read as one group. */}
                {onToggleActivityLog && (
                    <button
                        onClick={onToggleActivityLog}
                        className={`flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors ${showActivityLog
                                ? 'bg-emerald-100 dark:bg-emerald-900/40 text-emerald-600 dark:text-emerald-400'
                                : 'hover:bg-gray-200 dark:hover:bg-gray-700'
                            }`}
                        title={t('statusbar.activityLog')}
                    >
                        <ScrollText size={12} />
                        <span data-statusbar-label="status">{t('statusbar.log')}</span>
                        {activityLogCount > 0 && (
                            <span className="px-1 text-[9px] font-semibold leading-none bg-emerald-500 text-white rounded-full min-w-[16px] h-[16px] inline-flex items-center justify-center">
                                {activityLogCount > 99 ? '99+' : activityLogCount}
                            </span>
                        )}
                    </button>
                )}

                {/* AeroFile Button */}
                {onToggleAeroFile && (
                    <button
                        onClick={onToggleAeroFile}
                        className={`flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors ${aeroFileActive
                            ? 'bg-blue-100 dark:bg-blue-900/40 text-blue-600 dark:text-blue-400'
                            : 'hover:bg-gray-200 dark:hover:bg-gray-700'
                            }`}
                        title={t('statusBar.aerofileTitle')}
                    >
                        <FolderOpen size={12} />
                        <span data-statusbar-label="launcher">{t('statusBar.aerofile')}</span>
                    </button>
                )}

                {/* Cloud Button */}
                {onToggleCloud && (
                    <button
                        onClick={onToggleCloud}
                        className={`flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors ${cloudSyncing
                            ? 'bg-cyan-100 dark:bg-cyan-900/40 text-cyan-500'
                            : cloudEnabled && cloudPaused
                                ? 'bg-amber-100 dark:bg-amber-900/40 text-amber-600 dark:text-amber-400'
                                : cloudEnabled
                                    ? 'bg-cyan-100 dark:bg-cyan-900/40 text-cyan-600 dark:text-cyan-400'
                                    : 'hover:bg-gray-200 dark:hover:bg-gray-700'
                            }`}
                        title={cloudStopping ? t('aerosync.sync.stopping') : cloudPaused ? t('cloud.paused') : t('statusbar.aerocloudTitle')}
                    >
                        <Cloud size={12} className={cloudSyncing ? 'animate-pulse' : ''} />
                        <span data-statusbar-label="launcher">{cloudStopping ? t('aerosync.sync.stopping') : cloudSyncing ? t('statusBar.syncing') : cloudEnabled && cloudPaused ? t('cloud.paused') : t('cloud.title')}</span>
                        {cloudSyncing && <span className="w-1.5 h-1.5 rounded-full bg-cyan-500 animate-ping" />}
                    </button>
                )}

                {/* AeroShare receiver indicator + toggle (self-contained; renders
                    only once AeroShare is activated). Sits next to AeroCloud. */}
                <AeroShareStatusButton />

                {/* Sync Button */}
                {onToggleSync && isConnected && (
                    <button
                        onClick={onToggleSync}
                        className="flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors hover:bg-gray-200 dark:hover:bg-gray-700"
                        title={t('statusBar.syncFiles')}
                    >
                        <FolderSync size={12} />
                        <span data-statusbar-label="launcher">{t('syncPanel.title')}</span>
                    </button>
                )}

                {/* AeroAgent Button with AI Status */}
                {onToggleAeroAgent && (
                    <button
                        onClick={onToggleAeroAgent}
                        className={`flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors ${aeroAgentOpen
                            ? 'bg-green-100 dark:bg-green-900/40 text-green-600 dark:text-green-400'
                            : 'hover:bg-gray-200 dark:hover:bg-gray-700'
                            }`}
                        title={t('statusBar.aeroagentTitle')}
                    >
                        <Bot size={12} className={aiStatus === 'streaming' ? 'animate-pulse' : ''} />
                        <span data-statusbar-label="launcher">{t('statusBar.aeroagent')}</span>
                        {aiStatus === 'streaming' && (
                            <span className="w-1.5 h-1.5 rounded-full bg-green-500 animate-ping" />
                        )}
                        {aiStatus === 'tool-execution' && (
                            <span className="w-1.5 h-1.5 rounded-full bg-amber-500 animate-pulse" />
                        )}
                        {aiStatus === 'error' && (
                            <span className="w-1.5 h-1.5 rounded-full bg-red-500" />
                        )}
                    </button>
                )}

                {/* Debug Mode Badge */}
                {debugMode && onToggleDebug && (
                    <button
                        onClick={onToggleDebug}
                        className="flex items-center gap-1 px-2 py-0.5 rounded bg-amber-100 dark:bg-amber-900/40 text-amber-700 dark:text-amber-400 transition-colors hover:bg-amber-200 dark:hover:bg-amber-900/60"
                        title={t('statusBar.debugModeActive')}
                    >
                        <Bug size={12} />
                        <span data-statusbar-label="status" className="font-mono font-bold text-[10px]">{t('statusBar.debugBadge')}</span>
                    </button>
                )}

                {/* DevTools Toggle */}
                {onToggleDevTools && (
                    <button
                        onClick={onToggleDevTools}
                        className={`flex items-center gap-1.5 px-2 py-0.5 rounded transition-colors ${devToolsOpen
                            ? 'bg-purple-100 dark:bg-purple-900/40 text-purple-600 dark:text-purple-400'
                            : 'hover:bg-gray-200 dark:hover:bg-gray-700'
                            }`}
                        title={t('statusBar.devTools')}
                    >
                        <Code size={12} />
                        <span data-statusbar-label="launcher">{t('statusBar.devTools')}</span>
                    </button>
                )}

                {/* Language chip, LAST in the cluster and behind its own
                    divider. It was between the AeroAgent button and DevTools,
                    which split the Aero family in half and made a readout look
                    like one more app button. It is neither: it says which
                    language the app is in, and clicking it goes to the list.
                    The far right edge is where a status readout belongs, and
                    the divider says "this is not part of that group".

                    AeroFTP ships 47 interface languages and starts in English
                    by design (detectBrowserLanguage is deliberately disabled in
                    I18nContext), so a user whose language IS in the list has no
                    way of learning that from the running app: the selector
                    lives four clicks deep, in Settings > Appearance > Interface.
                    This is the signpost. Code only, no flag: a flag names a
                    country, and a language is not one. */}
                {onOpenLanguageSettings && (
                    <>
                        <div className="w-px h-4 bg-gray-300 dark:bg-gray-600" />
                        <button
                            onClick={onOpenLanguageSettings}
                            className="flex items-center px-1.5 py-0.5 rounded transition-colors hover:bg-gray-200 dark:hover:bg-gray-700 uppercase font-medium tracking-wide"
                            title={languageLabel}
                            aria-label={languageLabel}
                        >
                            {language}
                        </button>
                    </>
                )}

            </div>
        </div>
    );
};

export default StatusBar;
