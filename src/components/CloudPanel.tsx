// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroCloud Panel - Personal Multi-Protocol Cloud Sync
// Setup wizard, cloud dashboard, and sync controls

import React, { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { emit } from '@tauri-apps/api/event';
import { useTauriListener } from '../hooks/useTauriListener';
import { TransferProgressBar } from './TransferProgressBar';
import {
    Cloud, CloudOff, RefreshCw,
    Folder, FolderOpen, Settings, Play, Pause, Check, X,
    AlertCircle, Clock, Server,
    Loader2, Shield, History, Link2
} from 'lucide-react';
import { useTraySync } from '../hooks/useTraySync';
import { useGuardedClose } from '../hooks/useGuardedClose';
import { GuardedCloseConfirm } from './GuardedCloseConfirm';
import { saveCloudSettings } from '../hooks/useCloudSync';
import { SyncScheduler } from './SyncScheduler';
import { WatcherStatus } from './WatcherStatus';
import { SelectiveSyncTree } from './Sync/SelectiveSyncTree';
import { VersionBrowser } from './Sync/VersionBrowser';
import { VersionsCleanupQuestion } from './Sync/VersionsCleanupQuestion';
import { CloudPairsEditor } from './CloudPairsEditor';
import type { CloudPathPair } from '../types';
import { CloudReviewNotice, type CloudSkippedEntry } from './CloudReviewNotice';
import { ConfirmOverlay } from './common/ConfirmOverlay';
import { MODAL_Z } from '../utils/modalLayers';
import { useTranslation } from '../i18n';
import { logger } from '../utils/logger';
import { CloudSetupWizard } from './CloudSetupWizard';
import { AeroCloudMaturityBadge, useAeroCloudCaveat } from './AeroCloudProtocols';
import './CloudPanel.css';

// TypeScript interfaces matching Rust structs
export interface CloudConfig {
    enabled: boolean;
    paused?: boolean;
    cloud_name: string;
    local_folder: string;
    remote_folder: string;
    server_profile: string;
    server_profile_id?: string | null;
    sync_interval_secs: number;
    sync_on_change: boolean;
    sync_on_startup: boolean;
    exclude_patterns: string[];
    last_sync: string | null;
    conflict_strategy: 'ask_user' | 'keep_both' | 'prefer_local' | 'prefer_remote' | 'prefer_newer';
    public_url_base?: string | null;
    protocol_type: string;
    connection_params: Record<string, unknown>;
    excluded_folders: string[];
    versioning_strategy: CloudVersioningStrategy;
    // Folder type (Task 2): matches Rust CompareDirection (snake_case).
    sync_direction?: 'bidirectional' | 'local_to_remote' | 'remote_to_local';
    // Send-only / receive-only additive backup: when true (default) deletes on
    // the read side are not mirrored to the write side.
    preserve_remote_deletes?: boolean;
    update_only?: boolean;
    // Real-time watcher tuning (item 1). Debounce quiet period in ms (default
    // 1500) and cooldown between watcher-triggered syncs in seconds (default 30).
    watcher_debounce_ms?: number;
    watcher_cooldown_secs?: number;
    // The setup these folders belong to, set by the backend alone. It goes
    // back with every save: one from a setup replaced since is refused.
    setup_id?: string | null;
}

type CloudVersioningStrategy =
    | { type: 'disabled' }
    | { type: 'trash_can'; max_age_days?: number }
    | { type: 'simple'; max_copies?: number }
    | { type: 'staggered' };

type CloudVersioningSelectValue =
    | 'disabled'
    | 'trash_can_7'
    | 'trash_can_30'
    | 'trash_can_90'
    | 'simple_5'
    | 'staggered';

/**
 * Whether two JSON values are equal by value, whatever the order of their
 * keys; an absent value is `null`.
 */
function sameJson(left: unknown, right: unknown): boolean {
    const canonical = (value: unknown): unknown => {
        if (Array.isArray(value)) return value.map(canonical);
        if (value && typeof value === 'object') {
            return Object.fromEntries(Object.keys(value as Record<string, unknown>).sort()
                .map(key => [key, canonical((value as Record<string, unknown>)[key])]));
        }
        return value ?? null;
    };
    return JSON.stringify(canonical(left)) === JSON.stringify(canonical(right));
}

function toVersioningSelectValue(strategy?: CloudVersioningStrategy | null): CloudVersioningSelectValue {
    if (!strategy) {
        return 'trash_can_30';
    }

    switch (strategy.type) {
        case 'disabled':
            return 'disabled';
        case 'simple':
            return 'simple_5';
        case 'staggered':
            return 'staggered';
        case 'trash_can': {
            const days = strategy.max_age_days ?? 30;
            if (days === 7) return 'trash_can_7';
            if (days === 90) return 'trash_can_90';
            return 'trash_can_30';
        }
        default:
            return 'trash_can_30';
    }
}

function fromVersioningSelectValue(value: CloudVersioningSelectValue): CloudVersioningStrategy {
    switch (value) {
        case 'disabled':
            return { type: 'disabled' };
        case 'simple_5':
            return { type: 'simple', max_copies: 5 };
        case 'staggered':
            return { type: 'staggered' };
        case 'trash_can_7':
            return { type: 'trash_can', max_age_days: 7 };
        case 'trash_can_90':
            return { type: 'trash_can', max_age_days: 90 };
        case 'trash_can_30':
        default:
            return { type: 'trash_can', max_age_days: 30 };
    }
}

interface CloudSyncStatus {
    type: 'not_configured' | 'idle' | 'syncing' | 'paused' | 'has_conflicts' | 'error';
    last_sync?: string;
    next_sync?: string;
    current_file?: string;
    progress?: number;
    files_done?: number;
    files_total?: number;
    count?: number;
    message?: string;
}

interface SyncResult {
    uploaded: number;
    downloaded: number;
    deleted: number;
    skipped: number;
    skipped_details?: CloudSkippedEntry[];
    review_scope?: string;
    review_inventory_complete?: boolean;
    conflicts: number;
    /** The files `conflicts` counts, in an event that names its pair. */
    conflict_paths?: string[];
    /** The cycle went through the whole pair: no other file of it is a conflict. */
    conflicts_complete?: boolean;
    errors: string[];
    duration_secs: number;
    file_details?: { path: string; direction: string; size: number }[];
    /** Files a quick pass read and found the same on both sides, or gone from both. */
    settled_paths?: string[];
    /** The account whose cycle it was. */
    account?: number | null;
}

/** What the cycles of a pair left open, the errors by file and kind (`cloud_open_items` in Rust). */
type OpenItems = { conflicts: string[]; errors: Record<string, string> };

type PairTarget = { profile: string; local: string; remote: string };

/**
 * The pair a `review_scope` (`completion_payload` in Rust) is about, without
 * the profile id it starts with: only Sync Now carries one, and the background
 * cycles of the same folders must settle what it found.
 */
const pairOfScope = (scope: string) => scope.replace(/^\[(?:null|"(?:[^"\\]|\\.)*"),/, '[');

/**
 * Whether `scope`, as `pairOfScope` gives it, is of one of `pairs`. The cycle
 * of a pair saved with a `~/docs` or a `docs` folder, which are both under the
 * login folder, names the one it opened, `/home/u/docs`.
 */
const isScopeOf = (scope: string, pairs: PairTarget[]): boolean => {
    let named: unknown;
    try { named = JSON.parse(scope); } catch { return true; }
    if (!Array.isArray(named)) return true;
    const [profile, local, remote] = named;
    const opened = (folder: string): boolean => {
        const below = folder.replace(/^(~|\.)(?=\/|$)/u, '').replace(/^\/+|\/+$/gu, '');
        return !folder.startsWith('/') && String(remote).replace(/\/+$/u, '').endsWith(below && `/${below}`);
    };
    return pairs.some(pair => pair.profile === profile && pair.local === local
        && (pair.remote === remote || opened(pair.remote)));
};

interface CloudPanelProps {
    isOpen: boolean;
    onClose: () => void;
    /** Leaves AeroCloud for My Servers, offered by the setup when no profile can be used. */
    onOpenServers?: () => void;
    /** The account in the window, once known. */
    account?: number | null;
}

// Cloud Dashboard Component
const CloudDashboard: React.FC<{
    config: CloudConfig;
    status: CloudSyncStatus;
    /** Paused, with the transfers of the running cycle still ending. */
    stopping?: boolean;
    /** Something was left out, for later or with an error: no green check, nor "Synced". */
    leftOut?: boolean;
    onSyncNow: () => void;
    onPause: () => void;
    /** A Pause, Resume or Disable is in flight: the three wait for it. */
    lifecycleBusy?: boolean;
    onResume: () => void;
    onDisable: () => void;
    onOpenFolder: () => void;
    onSettings: () => void;
    onManagePairs: () => void;
    leaveDisabled?: boolean;
}> = ({ config, status, leftOut, stopping, onSyncNow, onPause, onResume, onDisable, onOpenFolder, onSettings, onManagePairs, leaveDisabled, lifecycleBusy }) => {
    const t = useTranslation();
    const caveatFor = useAeroCloudCaveat();
    const [countdown, setCountdown] = useState<string>('');

    // Countdown timer effect
    useEffect(() => {
        if (!config.last_sync || status.type === 'syncing' || status.type === 'paused') {
            setCountdown('');
            return;
        }

        const updateCountdown = () => {
            const lastSync = new Date(config.last_sync!).getTime();
            const intervalMs = config.sync_interval_secs * 1000;
            const nextSync = lastSync + intervalMs;
            const now = Date.now();
            const remainingMs = nextSync - now;

            if (remainingMs <= 0) {
                setCountdown(t('cloud.countdownSoon'));
            } else {
                const totalSecs = Math.floor(remainingMs / 1000);
                const hours = Math.floor(totalSecs / 3600);
                const mins = Math.floor((totalSecs % 3600) / 60);
                const secs = totalSecs % 60;
                if (hours > 0) {
                    setCountdown(`${hours}h ${mins.toString().padStart(2, '0')}m`);
                } else {
                    setCountdown(`${mins}:${secs.toString().padStart(2, '0')}`);
                }
            }
        };

        updateCountdown();
        const interval = setInterval(updateCountdown, 1000);
        return () => clearInterval(interval);
    }, [config.last_sync, config.sync_interval_secs, status.type, t]);

    const formatLastSync = (timestamp: string | null) => {
        if (!timestamp) return t('cloud.never');
        const date = new Date(timestamp);
        const now = new Date();
        const diffMs = now.getTime() - date.getTime();
        const diffMins = Math.floor(diffMs / 60000);

        if (diffMins < 1) return t('cloud.justNow');
        if (diffMins < 60) return t('cloud.minutesAgo', { count: diffMins });
        if (diffMins < 1440) return t('cloud.hoursAgo', { count: Math.floor(diffMins / 60) });
        return date.toLocaleDateString();
    };

    const getStatusIcon = () => {
        switch (status.type) {
            case 'syncing': return <RefreshCw className="spin" size={24} />;
            case 'paused': return <Pause size={24} />;
            case 'has_conflicts': return <AlertCircle size={24} />;
            case 'error': return <X size={24} />;
            default: return leftOut ? <AlertCircle size={24} /> : <Check size={24} />;
        }
    };

    const getStatusText = () => {
        switch (status.type) {
            case 'syncing':
                return `${t('cloud.syncing')}: ${status.current_file || t('cloud.starting')} (${status.progress?.toFixed(0) || 0}%)`;
            case 'paused': return t('cloud.paused');
            case 'has_conflicts': return t('cloud.conflictsCount', { count: status.count ?? 0 });
            case 'error': return status.message || t('cloud.error');
            default: return `${leftOut ? `${t('cloud.lastSync')}:` : t('cloud.synced')} ${formatLastSync(config.last_sync)}`;
        }
    };

    return (
        <div className="cloud-dashboard">
            <div className="dashboard-header">
                <div className={`status-indicator status-${status.type === 'idle' && leftOut ? 'has_conflicts' : status.type}`}>
                    {getStatusIcon()}
                </div>
                <div className="status-info">
                    <h2>{config.cloud_name || t('cloud.title')}</h2>
                    <p className="status-text">
                        {/* Alone in the live region: the progress and the countdown would be read out at every step. */}
                        <span role="status">{stopping ? t('aerosync.sync.stopping') : ''}</span>
                        {!stopping && getStatusText()}
                        {countdown && <span className="countdown"> • {t('common.next')}: {countdown}</span>}
                    </p>
                </div>
                <button onClick={onSettings} disabled={leaveDisabled} className="btn-icon disabled:opacity-50 disabled:cursor-not-allowed" title={t('common.settings')}>
                    <Settings size={20} />
                </button>
                <button onClick={onManagePairs} disabled={leaveDisabled} className="btn-icon disabled:opacity-50 disabled:cursor-not-allowed" title={t('cloud.managePairs') || 'Manage pairs'} style={{ marginLeft: 4 }}>
                    <Server size={20} />
                </button>
            </div>

            {status.type === 'syncing' && (
                <div className="px-3 py-1">
                    <TransferProgressBar
                        percentage={status.progress || 0}
                        currentFile={status.files_done || 0}
                        totalFiles={status.files_total || 0}
                        size="sm"
                        variant="gradient"
                    />
                </div>
            )}

            <div className="dashboard-cards">
                <div className="info-card info-card-clickable" onClick={onOpenFolder} title={t('cloud.openFolder')}>
                    <Folder size={20} />
                    <div>
                        <span className="label">{t('cloud.localFolder')}</span>
                        <span className="value">{config.local_folder} <FolderOpen size={12} className="inline ml-1 opacity-50" /></span>
                    </div>
                </div>

                <div className="info-card">
                    <Server size={20} />
                    <div>
                        <span className="label">{t('cloud.remoteFolder')}</span>
                        <span className="value">{config.remote_folder}</span>
                    </div>
                </div>

                <div className="info-card" title={caveatFor(config.protocol_type)}>
                    <Shield size={20} />
                    <div>
                        <span className="label">{t('cloud.protocolType')}</span>
                        <span className="value">
                            {(config.protocol_type || 'ftp').toUpperCase()} {config.server_profile && `\u00b7 ${config.server_profile}`}
                            <AeroCloudMaturityBadge protocol={config.protocol_type} className="ml-1.5" />
                        </span>
                    </div>
                </div>

                <div className="info-card">
                    <History size={20} />
                    <div>
                        <span className="label">{t('cloud.lastSync')}</span>
                        <span className="value">{formatLastSync(config.last_sync)}</span>
                    </div>
                </div>

                <div className="info-card">
                    <Clock size={20} />
                    <div>
                        <span className="label">{t('cloud.syncInterval')}</span>
                        <span className="value">
                            {config.sync_interval_secs >= 3600
                                ? t(Math.round(config.sync_interval_secs / 3600) === 1 ? 'syncPanel.intervalHoursOne' : 'syncPanel.intervalHoursMany', { count: Math.round(config.sync_interval_secs / 3600) })
                                : t('common.minutesCount', { count: Math.round(config.sync_interval_secs / 60) })
                            }
                        </span>
                    </div>
                </div>
            </div>

            <div className="dashboard-actions">
                <button
                    onClick={onSyncNow}
                    className="px-4 py-2 text-sm rounded-lg bg-blue-500 hover:bg-blue-600 text-white transition-colors flex items-center gap-1.5 disabled:opacity-50 disabled:cursor-not-allowed"
                    disabled={status.type === 'syncing'}
                >
                    <RefreshCw size={16} /> {t('cloud.syncNow')}
                </button>

                {status.type === 'paused' ? (
                    <button onClick={onResume} disabled={lifecycleBusy} className="px-4 py-2 text-sm rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors flex items-center gap-1.5 border border-gray-300 dark:border-gray-600 disabled:opacity-50 disabled:cursor-not-allowed">
                        <Play size={16} /> {t('cloud.resume')}
                    </button>
                ) : (
                    <button
                        onClick={onPause}
                        className="px-4 py-2 text-sm rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors flex items-center gap-1.5 border border-gray-300 dark:border-gray-600 disabled:opacity-50 disabled:cursor-not-allowed"
                        disabled={lifecycleBusy || status.type === 'not_configured'}
                    >
                        <Pause size={16} /> {t('cloud.pause')}
                    </button>
                )}

                <button onClick={onDisable} disabled={leaveDisabled} className="px-4 py-2 text-sm rounded-lg text-red-500 hover:bg-red-50 dark:hover:bg-red-500/10 transition-colors flex items-center gap-1.5 border border-red-200 dark:border-red-500/30 disabled:opacity-50 disabled:cursor-not-allowed">
                    <CloudOff size={16} /> {t('cloud.disable')}
                </button>
            </div>
        </div>
    );
};

// Main CloudPanel Component
export const CloudPanel: React.FC<CloudPanelProps> = ({ isOpen, onClose, onOpenServers, account }) => {
    const t = useTranslation();
    const [config, setConfig] = useState<CloudConfig | null>(null);
    const [status, setStatus] = useState<CloudSyncStatus>({ type: 'not_configured' });
    const [isLoading, setIsLoading] = useState(true);
    // An unreadable config file is not "not configured": showing the setup
    // wizard, or keeping an older config editable, would let a save replace it.
    const [configLoadError, setConfigLoadError] = useState<string | null>(null);
    // A failed post-sync refresh keeps the draft, and a refused save keeps the
    // settings open: both are shown in the settings view, not only logged.
    const [refreshError, setRefreshError] = useState<string | null>(null);
    const [settingsSaveError, setSettingsSaveError] = useState<string | null>(null);
    const [showSettings, setShowSettings] = useState(false);
    // The versions window, and the pair it opens on where one was asked for.
    const [versionsShown, setVersionsShown] = useState<{ scope?: string } | null>(null);
    // The automatic cleanup runs after the cycle has told how it ended.
    const [cleanups, setCleanups] = useState(0);
    useTauriListener('cloud_versions_cleanup', () => setCleanups(count => count + 1));
    const [showCloudPairs, setShowCloudPairs] = useState(false);
    const [pendingDisableConfirm, setPendingDisableConfirm] = useState(false);
    const [reauthRequired, setReauthRequired] = useState<{ provider: string; message: string } | null>(null);
    const [reviewByScope, setReviewByScope] = useState<Record<string, CloudSkippedEntry[]>>({});
    const [eventErrors, setErrorsByScope] = useState<Record<string, string[]>>({});
    const [workerErrors, setWorkerErrors] = useState<string[]>([]);
    // No cycle of a pair that is gone, or of the setup before, clears what its
    // last one reported.
    const keepScopes = (keep: (scope: string) => boolean) => {
        const kept = <T,>(previous: Record<string, T>): Record<string, T> =>
            Object.fromEntries(Object.entries(previous).filter(([scope]) => keep(scope)));
        setReviewByScope(kept);
        setErrorsByScope(kept);
        setConflictsByScope(kept);
    };
    // Why the last Resume or Disable was refused, with the name of the action.
    // Not the status, which the next cycle replaces and which would hide
    // Resume while paused.
    const [lifecycleError, setLifecycleError] = useState<string | null>(null);
    // The files left as conflicts, by pair. A cycle says only what it met: a
    // quick pass on other files, or the cycle of another pair, ends `idle`.
    const [eventConflicts, setConflictsByScope] = useState<Record<string, string[]>>({});
    // The events are lost when the app restarts: what they left open is read
    // again from its file. An error there has only its kind, so the one an
    // event gave for the same file is shown in its place.
    const [storedItems, setStoredItems] = useState<[string, OpenItems][]>([]);
    const conflictsByScope = { ...eventConflicts };
    const errorsByScope = { ...eventErrors };
    for (const [name, items] of storedItems) {
        const scope = pairOfScope(name);
        const errors = eventErrors[scope] ?? [];
        conflictsByScope[scope] = [...new Set([...(eventConflicts[scope] ?? []), ...items.conflicts])];
        errorsByScope[scope] = [...errors, ...Object.entries(items.errors)
            .filter(([path]) => !errors.some(error => error.startsWith(`${path}: `)))
            .map(([path, kind]) => `${path}: ${t(`syncPanel.errorKind.${kind}`)}`)];
    }
    const [hasCloudPairs, setHasCloudPairs] = useState<boolean | null>(null);
    // The pairs that are on, `null` while they are not known.
    const [pairsOn, setPairsOn] = useState<PairTarget[] | null>(null);
    // A pair removed, turned off or given another folder has no cycle left to
    // settle its conflicts, its errors and the files left for later. The main
    // configuration is synced only while there are no pairs.
    const ofPairsOn = <T,>(byScope: Record<string, T[]>): T[] => Object.entries(byScope)
        .filter(([scope]) => !config || pairsOn === null
            || isScopeOf(scope, hasCloudPairs ? pairsOn : [{ profile: config.server_profile, local: config.local_folder, remote: config.remote_folder }]))
        .flatMap(([, entries]) => entries);
    const reviewFiles = ofPairsOn(reviewByScope);
    const openConflicts = ofPairsOn(conflictsByScope).length;
    const cycleErrors = [...new Set([...ofPairsOn(errorsByScope), ...workerErrors])];
    const openErrors = cycleErrors.length > 0;
    const shownStatus: CloudSyncStatus = openConflicts > 0 && (status.type === 'idle' || status.type === 'has_conflicts')
        ? { type: 'has_conflicts', count: Math.max(status.count ?? 0, openConflicts) }
        : status;
    // The configuration as it was when the settings view opened. A click
    // outside the settings closes the whole panel, so while edits are not
    // saved it does nothing (Discussion #1527); the X and Cancel of the
    // settings view only leave it, as before.
    const [settingsBaseline, setSettingsBaseline] = useState<CloudConfig | null>(null);
    // The baseline as last written, for the post-sync refresh, which runs
    // after an await and would otherwise read the one it started with. Every
    // write goes through setBaseline, which writes the ref in the same call:
    // two refresh replies handled before React commits read each other's
    // baseline, never the one the render saw.
    const settingsBaselineRef = useRef(settingsBaseline);
    const setBaseline = (next: CloudConfig | null | ((prev: CloudConfig | null) => CloudConfig | null)) => {
        const value = typeof next === 'function' ? next(settingsBaselineRef.current) : next;
        settingsBaselineRef.current = value;
        setSettingsBaseline(value);
    };
    // Settings does not open while Pause, Resume or Disable is in flight
    // (pendingLifecycle, below): their result replaces the configuration and
    // would drop a draft opened meanwhile. Every entry (the dashboard button,
    // the re-authorize banner) goes through here.
    const openSettings = () => {
        if (pendingLifecycle > 0 || pendingCleanup > 0) return;
        setSettingsSaveError(null);
        setBaseline(config);
        setShowSettings(true);
        // A sync run from the tray, the watcher or the scheduler may have
        // placed a `~/...` folder since the panel last read the file: the
        // refresh brings the saved folder into the draft and the baseline
        // before a save could write the older form back.
        void loadConfig(true);
    };
    // Edits live in `config` until Save persists them, so Cancel and X must
    // hand the draft back to the baseline; otherwise a reopen would adopt the
    // unsaved values as its baseline and the dirty guard would never fire.
    // While a save is in flight they stay inert: restoring the baseline then
    // would show a target the backend has not stored yet (Discussion #1527).
    const [savingSettings, setSavingSettings] = React.useState(false);
    // Pause, Resume and Disable replace the configuration when they resolve:
    // Settings stays closed to new sessions while one is in flight, or an open
    // draft would be dropped unasked by replaceConfig.
    const [pendingLifecycle, setPendingLifecycle] = React.useState(0);
    const closeSettings = () => {
        if (savingSettings) return;
        setConfig(settingsBaseline);
        setShowSettings(false);
        // The baseline belongs to the settings session that just ended.
        setBaseline(null);
    };
    const settingsEdited = showSettings && JSON.stringify(config) !== JSON.stringify(settingsBaseline);
    // A save cannot be stopped: while it runs the whole settings view is busy,
    // so the backdrop stays inert even when there are no unsaved edits.
    const settingsGuard = useGuardedClose({ guard: savingSettings ? 'busy' : settingsEdited ? 'dirty' : null, onClose });
    // An answer about the old versions already sent goes on after a close, and
    // says here what it could not delete.
    const [pendingCleanup, setPendingCleanup] = React.useState(0);
    const countCleanup = React.useCallback((change: 1 | -1) => setPendingCleanup(pending => pending + change), []);
    const dashboardGuard = useGuardedClose({ guard: pendingCleanup > 0 ? 'busy' : null, onClose });
    // A settings session belongs to one configuration: when the configuration
    // is cleared or replaced from outside the settings view (Disable
    // resolving, setup completing, a reload), an open settings must close and
    // drop its baseline instead of editing or restoring the old one.
    // Bumped whenever the configuration is replaced or saved: a post-sync
    // refresh started before that carries an older file and is dropped.
    const configGeneration = useRef(0);
    // Every read of the file takes the next number, and only the latest
    // read's reply is applied: two refreshes can resolve out of order, and
    // the older file would bring back a folder the newer one placed. Closing
    // the panel takes a number too, so a reply still in flight is dropped
    // and the reopen reads the file again. While a full load is pending a
    // refresh stands in for it (`fullLoadPending`), so dropping the load
    // never leaves the panel without a configuration.
    const latestRead = useRef(0);
    const fullLoadPending = useRef(false);
    // Pause, Resume and Disable run one at a time (runLifecycle, below). One
    // started takes the panel from the reads: those still in flight began
    // before it and are dropped, and none starts until it lands, as its reply
    // is the configuration a read would bring back.
    const lifecycleRunning = useRef(false);
    // A settings save can start a new setup, and only its reply says that the
    // setup is this view's: a refresh that reads the file meanwhile would take
    // it for one made elsewhere and close the view before the save is done.
    // Its reply is held, and the file read again once the save ended.
    const settingsSaveRunning = useRef(false);
    const refreshHeldBySave = useRef(false);
    // The configuration as of the latest commit, for a reply that resolves
    // after an await.
    const configRef = useRef(config);
    useEffect(() => { configRef.current = config; }, [config]);
    // Whether the shown configuration failed to load, for the same reply.
    const configLoadErrorRef = useRef(configLoadError);
    useEffect(() => { configLoadErrorRef.current = configLoadError; }, [configLoadError]);
    // Bumped only when the configuration is replaced (a load, setup, Pause,
    // Resume, Disable), not when it is saved: a Sync Now, Pause, Resume,
    // Disable or excluded-folders reply that resolves after the panel shows
    // another configuration belongs to the one that asked, and is dropped.
    const configIdentity = useRef(0);
    const replaceConfig = (next: CloudConfig | null) => {
        configGeneration.current += 1;
        configIdentity.current += 1;
        setConfig(next);
        setShowSettings(false);
        setBaseline(null);
        setLifecycleError(null);
    };

    // Use modular tray sync hook. Pause/Resume/Disable now go through the
    // dedicated aerocloud commands (pause_aerocloud/resume_aerocloud/disable_aerocloud)
    // so only the start command is still needed here for Sync Now.
    const {
        isRunning: isBackgroundSyncRunning,
        startBackgroundSync,
        isStopping,
    } = useTraySync();

    // Load config on mount
    useEffect(() => {
        loadConfig();
    }, []);

    // An opened panel reads what changed while it was closed, the first time
    // too: the app mounts it closed when it starts, and cycles run before it
    // is opened. A panel mounted open has the load above. Closing drops the
    // replies still in flight.
    const mounted = useRef(false);
    useEffect(() => {
        const loadedByMount = !mounted.current;
        mounted.current = true;
        if (!isOpen) return;
        if (!loadedByMount) void loadConfig(true);
        return () => { latestRead.current += 1; };
    }, [isOpen]);

    // Listen for status changes: useTauriListener handles late-resolution cleanup
    useTauriListener<CloudSyncStatus>('cloud_status_change', (event) => {
        setStatus(event.payload);
    });

    useTauriListener<SyncResult>('cloud_sync_complete', (event) => {
        const result = event.payload;
        // A cycle may end after its account left the window: its files, errors
        // and conflicts are not for the one that came in.
        if (account !== undefined && result.account !== undefined && result.account !== account) return;
        // Only a complete, successful inventory can retire a pair's warnings.
        // Aggregated worker events carry no scope and must not duplicate them.
        // A quick pass that moved a file, or read it and found it the same on
        // both sides, has settled what was left of it: a wait for a later
        // cycle, a conflict, an error.
        const done = new Set([...(result.file_details ?? []).map(file => file.path), ...(result.settled_paths ?? [])]);
        if (result.review_scope !== undefined) {
            const scope = pairOfScope(result.review_scope);
            setConflictsByScope(previous => ({ ...previous, [scope]: [...new Set([
                ...(result.conflicts_complete ? [] : (previous[scope] ?? []).filter(path => !done.has(path))),
                ...(result.conflict_paths ?? []),
            ])] }));
            setReviewByScope(previous => {
                const incoming = (result.skipped_details ?? []).filter(entry => entry.needs_review || entry.left_out || entry.deferred);
                const kept = result.review_inventory_complete ? []
                    : (previous[scope] ?? []).filter(entry => !entry.deferred || !done.has(entry.path));
                const byPath = new Map(kept.map(entry => [entry.path, entry]));
                incoming.forEach(entry => byPath.set(entry.path, entry));
                return { ...previous, [scope]: [...byPath.values()] };
            });
            const settled = (error: string) => [...done].some(path => error.startsWith(`${path}: `));
            setErrorsByScope(previous => ({ ...previous, [scope]: result.review_inventory_complete
                ? result.errors : [...new Set([...(previous[scope] ?? []).filter(error => !settled(error)), ...result.errors])] }));
        } else {
            setWorkerErrors(result.errors);
        }
        if (result.errors.length > 0) {
            logger.debug(`Sync completed with ${result.errors.length} errors`);
        } else {
            logger.debug(
                `Synced: ↑${result.uploaded} ↓${result.downloaded} files`
            );
        }
        // The cycle saved a new last_sync. A closed panel reads it when opened.
        if (isOpen) void loadConfig(true);
    });

    useTauriListener<{ provider: string; reason: string; message: string }>('cloud-reauth-required', (event) => {
        setReauthRequired({ provider: event.payload.provider, message: event.payload.message });
    });

    const loadConfig = async (requestedRefresh = false) => {
        if (lifecycleRunning.current) return;
        const read = ++latestRead.current;
        if (!requestedRefresh) fullLoadPending.current = true;
        const refresh = requestedRefresh && !fullLoadPending.current;
        // A refresh only merges last_sync: the full-panel loading view would
        // unmount an open settings draft behind an unguarded backdrop.
        if (!refresh) setIsLoading(true);
        const generation = configGeneration.current;
        const superseded = () => read !== latestRead.current;
        try {
            let cfg: CloudConfig;
            try {
                cfg = await invoke<CloudConfig>('get_cloud_config');
            } catch (error) {
                if (superseded()) return;
                console.error('Failed to load cloud config:', error);
                // A failed refresh leaves the configuration and an open draft
                // as they are; a failed full load clears them, so nothing
                // older stays editable over the unreadable file.
                if (refresh) {
                    setRefreshError(String(error));
                } else {
                    replaceConfig(null);
                    setConfigLoadError(String(error));
                }
                return;
            }
            // A refresh that read the file before a save or a replacement
            // would bring an older folder back into the newer configuration.
            if (superseded()) return;
            if (refresh && generation !== configGeneration.current) return;
            if (refresh && settingsSaveRunning.current) {
                refreshHeldBySave.current = true;
                return;
            }
            setRefreshError(null);
            // A file that names another account (another profile or local
            // folder) is not this configuration's: it replaces the panel's,
            // with any draft, instead of lending it a folder.
            // The connection parameters are compared by value: they can name
            // another endpoint with the same profile and folders. So can the
            // setup: AeroCloud disabled and set up again elsewhere on the same
            // ones, whose file refuses a save from the setup shown. No shown
            // configuration is the same account unless it failed to load:
            // then the file read now replaces the error, while one cleared by
            // Disable stays cleared.
            const shown = configRef.current;
            const sameAccount = shown ? (
                (shown.server_profile_id ?? null) === (cfg.server_profile_id ?? null)
                && shown.server_profile === cfg.server_profile
                && shown.local_folder === cfg.local_folder
                && shown.protocol_type === cfg.protocol_type
                && sameJson(shown.connection_params, cfg.connection_params)
                && (shown.setup_id ?? null) === (cfg.setup_id ?? null)
            ) : !configLoadErrorRef.current;
            if (refresh && sameAccount) {
                // A sync moves last_sync, and places a `~/...` remote folder
                // under the login folder and saves the absolute path. Both
                // persisted fields are merged into the draft and the
                // baseline: an open settings view is neither closed nor
                // marked dirty by the refresh, and a later save of another
                // setting never writes the `~` form back over the placed
                // folder. A folder the user edited in the draft stays theirs.
                // A configuration cleared meanwhile (Disable) stays cleared: a
                // late refresh must not bring the disabled setup back.
                const savedFolder = settingsBaselineRef.current?.remote_folder;
                setConfig(prev => prev ? {
                    ...prev,
                    last_sync: cfg.last_sync,
                    remote_folder: savedFolder === undefined || prev.remote_folder === savedFolder ? cfg.remote_folder : prev.remote_folder,
                } : prev);
                setBaseline(prev => prev ? { ...prev, last_sync: cfg.last_sync, remote_folder: cfg.remote_folder } : prev);
            } else {
                setConfigLoadError(null);
                replaceConfig(cfg);
            }
            // The configuration this read installed or merged into: a later
            // read, a save or a replacement while the pairs or the status are
            // read owns the panel, and these replies are dropped.
            const installed = configGeneration.current;
            const disowned = () => superseded() || installed !== configGeneration.current;
            // Pair-specific settings own Update whenever pairs exist. Failure
            // to read them must not expose an ineffective legacy checkbox.
            const pairs = await invoke<{ pairs: CloudPathPair[] }>('get_cloud_pairs_config').catch(() => null);
            if (disowned()) return;
            setHasCloudPairs(pairs ? pairs.pairs.length > 0 : null);
            if (pairs) {
                const targets = pairs.pairs.map(pair => ({ on: pair.enabled, profile: pair.server_profile, local: pair.local_path, remote: pair.remote_path }));
                setPairsOn(targets.filter(pair => pair.on));
                const setup = { profile: cfg.server_profile, local: cfg.local_folder, remote: cfg.remote_folder };
                keepScopes(scope => isScopeOf(scope, targets.length > 0 ? targets : [setup]));
            } else setPairsOn(null);

            if (cfg.enabled) {
                const sts = await invoke<CloudSyncStatus>('get_cloud_status');
                if (disowned()) return;
                // The reply is read from the file, which knows a pause but not
                // how the last cycle ended nor that one is running: over the
                // same setup its `idle` leaves what the events said.
                setStatus(prev => refresh && sameAccount && sts.type === 'idle'
                    && (prev.type === 'has_conflicts' || prev.type === 'error' || prev.type === 'syncing') ? prev : sts);
            }
            const stored = await invoke<[string, OpenItems][]>('get_cloud_open_items').catch(() => []);
            if (disowned()) return;
            setStoredItems(stored);
        } catch (error) {
            console.error('Failed to load cloud config:', error);
        } finally {
            if (!refresh && !superseded()) {
                fullLoadPending.current = false;
                setIsLoading(false);
            }
        }
    };

    const handleSetupComplete = (newConfig: CloudConfig) => {
        replaceConfig(newConfig);
        setStatus({ type: 'idle' });
        // Notify parent that cloud is now active
        emit('cloud-sync-status', { status: 'active', message: t('cloud.aerocloudEnabled') });
        logger.debug('AeroCloud enabled successfully!');
    };

    const handleSyncNow = async () => {
        logger.debug('Starting sync...');
        setStatus({ type: 'syncing', current_file: 'Scanning...', progress: 0 });
        const asked = configIdentity.current;
        try {
            // Start background sync if not already running
            if (!isBackgroundSyncRunning) {
                await startBackgroundSync();
            }
            // The sync command takes no configuration: it syncs whichever one
            // is saved when it runs, so it is not sent for a replaced one.
            if (asked !== configIdentity.current) return;
            const result = await invoke<string>('trigger_cloud_sync');
            logger.debug('Sync result:', result);
            if (asked !== configIdentity.current) return;
            // The cycle's own events say how it ended: conflicts and errors stay.
            setStatus(prev => prev.type === 'syncing' ? { type: 'idle' } : prev);
            // Reload config to update last_sync: a refresh, not a new
            // configuration: an open settings draft must survive it.
            loadConfig(true);
        } catch (error) {
            console.error('Sync failed:', error);
            if (asked !== configIdentity.current) return;
            setStatus({ type: 'error', message: String(error) });
        }
    };

    // Pause, Resume and Disable run one at a time: each replaces the
    // configuration, so a second one started meanwhile asked under an
    // identity the first moves on, and its reply (a successful Disable
    // included) was dropped. A ref, not the pending count, so two clicks in
    // the same tick are both caught; the buttons are disabled meanwhile.
    const runLifecycle = async (command: () => Promise<void>) => {
        if (lifecycleRunning.current) return;
        lifecycleRunning.current = true;
        latestRead.current += 1;
        setPendingLifecycle(c => c + 1);
        setLifecycleError(null);
        try {
            await command();
        } finally {
            lifecycleRunning.current = false;
            setPendingLifecycle(c => c - 1);
        }
    };

    const handlePause = () => runLifecycle(async () => {
        const asked = configIdentity.current;
        try {
            const updated = await invoke<CloudConfig>('pause_aerocloud');
            if (asked !== configIdentity.current) return;
            replaceConfig(updated);
            setStatus({ type: 'paused' });
            logger.debug('Sync paused');
        } catch (error) {
            console.error('Failed to pause sync:', error);
        }
    });

    const handleResume = () => runLifecycle(async () => {
        const asked = configIdentity.current;
        try {
            const updated = await invoke<CloudConfig>('resume_aerocloud');
            if (asked !== configIdentity.current) return;
            replaceConfig(updated);
            // Still paused: a folder waits on for its account.
            setStatus(updated.paused ? { type: 'paused' } : { type: 'idle', last_sync: config?.last_sync || undefined });
            logger.debug('Sync resumed');
        } catch (error) {
            console.error('Failed to resume sync:', error);
            if (asked === configIdentity.current) setLifecycleError(`${t('cloud.resume')}: ${error}`);
        }
    });

    const handleDisable = () => {
        // Disable is destructive: it wipes the AeroCloud configuration and
        // forces the user to run the setup wizard again. Confirm before acting.
        // The `t(...) || '...'` this used to carry protected nothing: `t()`
        // returns the key when it does not resolve, and a key is truthy.
        if (lifecycleRunning.current) return;
        setPendingDisableConfirm(true);
    };

    const performDisable = () => runLifecycle(async () => {
        setPendingDisableConfirm(false);
        const asked = configIdentity.current;
        try {
            await invoke('disable_aerocloud');
            if (asked !== configIdentity.current) return;
            replaceConfig(null);
            keepScopes(() => false);
            setStatus({ type: 'not_configured' });
            logger.debug('AeroCloud disabled');
        } catch (error) {
            logger.error('Failed to disable:', error);
            if (asked !== configIdentity.current) return;
            setLifecycleError(`${t('cloud.disable')}: ${error}`);
        }
    });

    const handleOpenFolder = async () => {
        if (config?.local_folder) {
            try {
                await invoke('open_in_file_manager', { path: config.local_folder });
            } catch (error) {
                logger.error('Failed to open folder:', error);
            }
        }
    };

    // Don't render if not open
    if (!isOpen) return null;

    if (isLoading) {
        return (
            <div className="fixed inset-0 bg-black/60 z-[9999] flex items-center justify-center backdrop-blur-sm" onClick={onClose} role="dialog" aria-modal="true" aria-label={t('cloud.dialogLoadingLabel')}>
                <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl p-8 max-w-2xl w-full mx-4 max-h-[90vh] overflow-auto" onClick={e => e.stopPropagation()}>
                    <div className="flex items-center justify-center gap-3">
                        <Loader2 className="animate-spin" size={32} />
                        <p>{t('common.loading')} {t('cloud.title')}...</p>
                    </div>
                </div>
            </div>
        );
    }

    if (configLoadError) {
        return (
            <div className="fixed inset-0 bg-black/60 z-[9999] flex items-center justify-center backdrop-blur-sm" onClick={onClose} role="dialog" aria-modal="true" aria-label={t('cloud.title')}>
                <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl p-6 max-w-xl w-full mx-4 flex flex-col items-center text-center" onClick={e => e.stopPropagation()}>
                    <AlertCircle className="text-red-500 mb-4" size={28} />
                    <p role="alert" className="text-sm text-gray-600 dark:text-gray-300 max-w-md break-words">{t('common.settingsLoadFailed', { error: configLoadError })}</p>
                    <div className="flex gap-3 mt-6">
                        <button onClick={onClose} className="px-4 py-2 rounded-lg bg-gray-200 dark:bg-gray-700 hover:bg-gray-300 dark:hover:bg-gray-600 text-sm">{t('common.close')}</button>
                        <button onClick={() => void loadConfig()} className="px-4 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-600 text-white text-sm">{t('common.retry')}</button>
                    </div>
                </div>
            </div>
        );
    }

    // Show setup wizard if not configured
    if (!config?.enabled) {
        return (
            <div className="fixed inset-0 bg-black/60 z-[9999] flex items-center justify-center backdrop-blur-sm" onClick={onClose} role="dialog" aria-modal="true" aria-label={t('cloud.dialogSetupLabel')}>
                <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl p-6 max-w-xl w-full mx-4 max-h-[90vh] overflow-y-auto" onClick={e => e.stopPropagation()}>
                    <div className="flex items-center justify-between mb-4">
                        <h2 className="text-xl font-semibold flex items-center gap-2"><Cloud className="text-cyan-500" /> {t('cloud.title')} {t('cloud.setup')}</h2>
                        <button onClick={onClose} className="p-2 hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg" title={t('common.close')}><X size={20} /></button>
                    </div>
                    <CloudSetupWizard
                        onComplete={handleSetupComplete}
                        onCancel={onClose}
                        onOpenServers={onOpenServers && (() => { onClose(); onOpenServers(); })}
                    />
                </div>
            </div>
        );
    }

    // Opened from the settings as well as from the dashboard.
    const versionsWindow = versionsShown && <VersionBrowser initialScope={versionsShown.scope} refreshKey={`${config?.last_sync} ${cleanups}`} onClose={() => setVersionsShown(null)} />;

    // Show settings panel
    if (showSettings) {
        const syncSecs = config?.sync_interval_secs || 300;
        const isHours = syncSecs >= 3600;
        const syncIntervalValue = isHours ? Math.round(syncSecs / 3600) : Math.round(syncSecs / 60);

        return (
            <div className="fixed inset-0 bg-black/60 z-[9999] flex items-start justify-center backdrop-blur-sm overflow-y-auto py-6" onClick={settingsGuard.onBackdropClick} role="dialog" aria-modal="true" aria-label={t('cloud.dialogSettingsLabel')}>
                <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl max-w-4xl w-full mx-4 my-auto flex flex-col max-h-[90vh]" onClick={e => e.stopPropagation()}>
                    <div className="flex items-center justify-between p-6 pb-4 border-b border-gray-200 dark:border-gray-700">
                        <h2 className="text-xl font-semibold flex items-center gap-2"><Settings className="text-cyan-500" /> {t('cloud.title')} {t('common.settings')}</h2>
                        <button onClick={closeSettings} disabled={savingSettings} className="p-2 hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg disabled:opacity-50"><X size={20} /></button>
                    </div>

                    <fieldset disabled={savingSettings} className="grid grid-cols-1 md:grid-cols-2 gap-6 p-6 overflow-y-auto border-0 m-0 min-w-0">
                        {/* LEFT COLUMN: Connection & Location */}
                        <section className="space-y-4">
                            <h3 className="text-xs font-semibold text-gray-500 dark:text-gray-400 uppercase tracking-wide">{t('cloud.sectionConnection')}</h3>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.cloudName')}</label>
                                <input
                                    type="text"
                                    value={config?.cloud_name || ''}
                                    onChange={e => setConfig(prev => prev ? { ...prev, cloud_name: e.target.value } : null)}
                                    className="w-full px-3 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    placeholder={t('cloud.cloudNamePlaceholder')}
                                />
                                <p className="text-xs text-gray-400 mt-1">{t('cloud.cloudNameDesc')}</p>
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.localFolder')}</label>
                                <input
                                    type="text"
                                    value={config?.local_folder || ''}
                                    readOnly
                                    className="w-full px-3 py-2 bg-gray-100 dark:bg-gray-700 rounded-lg text-sm"
                                />
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.remoteFolder')}</label>
                                <input
                                    type="text"
                                    value={config?.remote_folder || '/cloud/'}
                                    onChange={e => setConfig(prev => prev ? { ...prev, remote_folder: e.target.value } : null)}
                                    className="w-full px-3 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    placeholder="/cloud/"
                                />
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.serverProfile')}</label>
                                <input
                                    type="text"
                                    value={config?.server_profile || ''}
                                    readOnly
                                    className="w-full px-3 py-2 bg-gray-100 dark:bg-gray-700 rounded-lg text-sm"
                                />
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-1 flex items-center gap-2">
                                    <Link2 size={14} /> {t('cloud.publicUrlBase')}
                                    <span className="text-xs text-gray-400 font-normal">({t('cloud.forSharing')})</span>
                                </label>
                                <input
                                    type="text"
                                    value={config?.public_url_base || ''}
                                    onChange={e => setConfig(prev => prev ? {
                                        ...prev,
                                        public_url_base: e.target.value || null
                                    } : null)}
                                    className="w-full px-3 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    placeholder="https://cloud.yourdomain.com/"
                                />
                                <p className="text-xs text-gray-400 mt-1">
                                    {t('cloud.publicUrlDesc')}
                                </p>
                            </div>
                        </section>

                        {/* RIGHT COLUMN: Sync & Versioning */}
                        <section className="space-y-4">
                            <h3 className="text-xs font-semibold text-gray-500 dark:text-gray-400 uppercase tracking-wide">{t('cloud.sectionSync')}</h3>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.syncInterval')}</label>
                                <div className="flex items-center gap-2">
                                    <input
                                        type="number"
                                        min="1"
                                        max={isHours ? 168 : 1440}
                                        value={syncIntervalValue}
                                        onChange={e => {
                                            const val = Math.max(1, parseInt(e.target.value) || 1);
                                            setConfig(prev => prev ? {
                                                ...prev,
                                                sync_interval_secs: isHours ? val * 3600 : val * 60
                                            } : null);
                                        }}
                                        className="w-20 px-3 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm text-center"
                                    />
                                    <select
                                        value={isHours ? 'hours' : 'minutes'}
                                        onChange={e => {
                                            setConfig(prev => prev ? {
                                                ...prev,
                                                sync_interval_secs: e.target.value === 'hours' ? syncIntervalValue * 3600 : syncIntervalValue * 60
                                            } : null);
                                        }}
                                        className="px-2 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    >
                                        <option value="minutes">{t('settings.minutes')}</option>
                                        <option value="hours">{t('cloud.hours')}</option>
                                    </select>
                                </div>
                                <p className="text-xs text-gray-400 mt-1">{t('cloud.syncIntervalDesc')}</p>
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.watcherDebounce')}</label>
                                <input
                                    type="number"
                                    min="100"
                                    max="60000"
                                    step="100"
                                    value={config?.watcher_debounce_ms ?? 1500}
                                    onChange={e => {
                                        const val = Math.min(60000, Math.max(100, parseInt(e.target.value) || 1500));
                                        setConfig(prev => prev ? { ...prev, watcher_debounce_ms: val } : null);
                                    }}
                                    className="w-24 px-3 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm text-center"
                                />
                                <p className="text-xs text-gray-400 mt-1">{t('cloud.watcherDebounceDesc')}</p>
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-1">{t('cloud.watcherCooldown')}</label>
                                <input
                                    type="number"
                                    min="0"
                                    max="3600"
                                    step="5"
                                    value={config?.watcher_cooldown_secs ?? 30}
                                    onChange={e => {
                                        const val = Math.min(3600, Math.max(0, parseInt(e.target.value) || 0));
                                        setConfig(prev => prev ? { ...prev, watcher_cooldown_secs: val } : null);
                                    }}
                                    className="w-24 px-3 py-2 bg-white dark:bg-gray-900 border border-gray-300 dark:border-gray-600 rounded-lg text-sm text-center"
                                />
                                <p className="text-xs text-gray-400 mt-1">{t('cloud.watcherCooldownDesc')}</p>
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-2">{t('cloud.syncDirection')}</label>
                                <select
                                    className="w-full px-3 py-2 rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-sm"
                                    value={config?.sync_direction || 'bidirectional'}
                                    onChange={(e) => {
                                        setConfig(prev => prev ? { ...prev, sync_direction: e.target.value as CloudConfig['sync_direction'] } : null);
                                    }}
                                >
                                    <option value="bidirectional">{t('cloud.directionBidirectional')}</option>
                                    <option value="local_to_remote">{t('cloud.directionSendOnly')}</option>
                                    <option value="remote_to_local">{t('cloud.directionReceiveOnly')}</option>
                                </select>
                                <p className="text-xs text-gray-400 mt-1">{t('cloud.syncDirectionDesc')}</p>
                                {config?.sync_direction && config.sync_direction !== 'bidirectional' && (
                                    <>
                                        <label className="flex items-center gap-2 mt-2 text-sm">
                                            <input
                                                type="checkbox"
                                                checked={config?.preserve_remote_deletes ?? true}
                                                onChange={(e) => setConfig(prev => prev ? { ...prev, preserve_remote_deletes: e.target.checked } : null)}
                                            />
                                            {t('cloud.preserveRemoteDeletes')}
                                        </label>
                                        <p className="text-xs text-gray-400 mt-1">{t('cloud.preserveRemoteDeletesDesc')}</p>
                                        {hasCloudPairs === false && <><label className="flex items-center gap-2 mt-2 text-sm">
                                            <input type="checkbox" checked={config.update_only === true}
                                                onChange={event => setConfig(prev => prev ? { ...prev, update_only: event.target.checked } : null)} />
                                            {t('aerosync.updateOnly')}
                                        </label>
                                        <p className="text-xs text-gray-400 mt-1">{t('cloud.updateOnlyHint')}</p></>}
                                    </>
                                )}
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-2">{t('cloud.selectiveSync')}</label>
                                <SelectiveSyncTree
                                    excludedFolders={config?.excluded_folders || []}
                                    onSave={async (folders) => {
                                        const asked = configIdentity.current;
                                        try {
                                            await invoke('update_excluded_folders', { excludedFolders: folders });
                                            if (asked !== configIdentity.current) return;
                                            setConfig(prev => prev ? { ...prev, excluded_folders: folders } : null);
                                            // Persisted immediately, so it must not count as an unsaved edit.
                                            setBaseline(prev => prev ? { ...prev, excluded_folders: folders } : prev);
                                        } catch (e) {
                                            console.error('Failed to update excluded folders:', e);
                                        }
                                    }}
                                />
                            </div>

                            <div>
                                <label className="block text-sm font-medium mb-2">{t('cloud.versioningStrategy')}</label>
                                <select
                                    className="w-full px-3 py-2 rounded border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-sm"
                                    value={toVersioningSelectValue(config?.versioning_strategy)}
                                    onChange={(e) => {
                                        const nextStrategy = fromVersioningSelectValue(
                                            e.target.value as CloudVersioningSelectValue
                                        );
                                        setConfig(prev => prev ? { ...prev, versioning_strategy: nextStrategy } : null);
                                    }}
                                >
                                    <option value="disabled">{t('cloud.versioningDisabled')}</option>
                                    <option value="trash_can_30">{t('cloud.versioningTrashCan')}</option>
                                    <option value="trash_can_7">{t('cloud.versioningTrashCan7')}</option>
                                    <option value="trash_can_90">{t('cloud.versioningTrashCan90')}</option>
                                    <option value="simple_5">{t('cloud.versioningSimple')}</option>
                                    <option value="staggered">{t('cloud.versioningStaggered')}</option>
                                </select>
                                <p className="text-xs text-gray-400 mt-1">
                                    {t('cloud.versioningDesc')}
                                </p>
                                <button
                                    className="mt-2 text-xs text-blue-500 hover:text-blue-400 flex items-center gap-1"
                                    onClick={() => setVersionsShown({})}
                                >
                                    <History size={12} /> {t('cloud.browseVersions')}
                                </button>
                            </div>

                            <div className="pt-2 border-t border-gray-200 dark:border-gray-700">
                                <SyncScheduler />
                            </div>

                            <div className="pt-2 border-t border-gray-200 dark:border-gray-700">
                                <WatcherStatus watchPath={config?.local_folder} />
                            </div>
                        </section>
                    </fieldset>

                    {(refreshError || settingsSaveError) && (
                        <div role="alert" className="mx-6 mt-4 p-3 rounded-lg bg-red-50 dark:bg-red-900/20 border border-red-200 dark:border-red-700 text-sm text-red-700 dark:text-red-300 break-words space-y-2">
                            {refreshError && (
                                <div className="flex items-start justify-between gap-3">
                                    <span>{t('common.settingsRefreshFailed', { error: refreshError })}</span>
                                    <button onClick={() => void loadConfig(true)} disabled={savingSettings} className="shrink-0 underline disabled:opacity-50">{t('common.retry')}</button>
                                </div>
                            )}
                            {settingsSaveError && <div>{t('common.saveFailed', { error: settingsSaveError })}</div>}
                        </div>
                    )}

                    {/* Footer: full width */}
                    <div className="flex gap-3 p-6 pt-4 border-t border-gray-200 dark:border-gray-700">
                        <button
                            onClick={async () => {
                                if (config && settingsBaseline && !savingSettings) {
                                    setSavingSettings(true);
                                    settingsSaveRunning.current = true;
                                    const asked = configIdentity.current;
                                    try {
                                        const saved = await saveCloudSettings(config, settingsBaseline);
                                        settingsSaveRunning.current = false;
                                        if (asked !== configIdentity.current) return;
                                        configGeneration.current += 1;
                                        if (saved) {
                                            configRef.current = saved;
                                            setConfig(saved);
                                        }
                                        // Sync interval to SyncSchedule so the background worker uses the correct value.
                                        // The schedule is one for all and its commands
                                        // take no configuration: it is written, and the
                                        // view closed, only while this save's
                                        // configuration is the one shown.
                                        try {
                                            const schedule = await invoke<Record<string, unknown>>('get_sync_schedule_cmd');
                                            if (schedule && asked === configIdentity.current) {
                                                await invoke('save_sync_schedule_cmd', {
                                                    schedule: { ...schedule, interval_secs: config.sync_interval_secs }
                                                });
                                            }
                                        } catch { /* scheduler may not be initialized yet */ }
                                        if (asked !== configIdentity.current) return;
                                        setSettingsSaveError(null);
                                        setShowSettings(false);
                                        // What was saved is now the configuration: the
                                        // old baseline would read the saved folder as a
                                        // draft edit and keep it over a later placement.
                                        setBaseline(null);
                                        logger.debug('Settings saved!');
                                    } catch (e) {
                                        console.error('Failed to save settings:', e);
                                        if (asked !== configIdentity.current) return;
                                        setSettingsSaveError(String(e));
                                    } finally {
                                        settingsSaveRunning.current = false;
                                        setSavingSettings(false);
                                        if (refreshHeldBySave.current) {
                                            refreshHeldBySave.current = false;
                                            void loadConfig(true);
                                        }
                                    }
                                }
                            }}
                            disabled={savingSettings}
                            className="flex-1 py-2 bg-cyan-500 hover:bg-cyan-600 text-white rounded-lg font-medium disabled:opacity-60"
                        >
                            {t('common.save')} {t('common.settings')}
                        </button>
                        <button
                            onClick={closeSettings}
                            disabled={savingSettings}
                            className="flex-1 py-2 bg-gray-200 dark:bg-gray-700 hover:bg-gray-300 dark:hover:bg-gray-600 rounded-lg font-medium disabled:opacity-50"
                        >
                            {t('common.cancel')}
                        </button>
                    </div>
                </div>
                {versionsWindow}
            </div>
        );
    }

    // Show dashboard
    return (
        <div className="fixed inset-0 bg-black/60 z-[9999] flex items-center justify-center backdrop-blur-sm" onClick={dashboardGuard.onBackdropClick} role="dialog" aria-modal="true" aria-label={t('cloud.dialogDashboardLabel')}>
            <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl p-6 max-w-2xl w-full mx-4 max-h-[90vh] overflow-y-auto" onClick={e => e.stopPropagation()}>
                <div className="flex items-center justify-between mb-4">
                    <h2 className="text-xl font-semibold flex items-center gap-2"><Cloud className="text-cyan-500" /> {t('cloud.title')}</h2>
                    <button onClick={dashboardGuard.requestClose} className="p-2 hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg" title={t('common.close')}><X size={20} /></button>
                </div>
                {reauthRequired && (
                    <div className="mb-4 p-3 rounded-lg bg-red-100 dark:bg-red-900/30 border border-red-300 dark:border-red-700 flex items-center justify-between">
                        <div className="flex items-center gap-2 text-sm text-red-800 dark:text-red-300">
                            <Shield size={16} />
                            <span>{reauthRequired.provider.toUpperCase()}: {t('cloud.reauthRequired')}</span>
                        </div>
                        <button
                            onClick={() => { setReauthRequired(null); openSettings(); }}
                            disabled={pendingLifecycle > 0 || pendingCleanup > 0}
                            className="px-3 py-1 text-xs font-medium rounded bg-red-600 text-white hover:bg-red-700 disabled:opacity-50 disabled:cursor-not-allowed"
                        >
                            {t('cloud.reauthorize') || 'Re-authorize'}
                        </button>
                    </div>
                )}
                {lifecycleError && (
                    <div role="alert" className="mb-4 p-3 rounded-lg bg-red-50 dark:bg-red-900/20 border border-red-200 dark:border-red-700 text-sm text-red-700 dark:text-red-300 break-words">
                        {lifecycleError}
                    </div>
                )}
                <CloudReviewNotice entries={reviewFiles} errors={cycleErrors} />
                <VersionsCleanupQuestion onShowVersions={scope => setVersionsShown({ scope })} onPending={countCleanup} refreshKey={`${config.last_sync} ${cleanups} ${!!versionsShown}`} />
                <CloudDashboard
                    config={config}
                    status={shownStatus}
                    leftOut={openErrors || reviewFiles.some(entry => entry.left_out || entry.deferred)}
                    stopping={isStopping}
                    onSyncNow={handleSyncNow}
                    onPause={handlePause}
                    onResume={handleResume}
                    onDisable={handleDisable}
                    lifecycleBusy={pendingLifecycle > 0}
                    onOpenFolder={handleOpenFolder}
                    onSettings={openSettings}
                    onManagePairs={() => { if (!lifecycleRunning.current) setShowCloudPairs(true); }}
                    leaveDisabled={pendingLifecycle > 0 || pendingCleanup > 0}
                />
            </div>
            {versionsWindow}
            {dashboardGuard.confirmOpen && dashboardGuard.confirmKind && (
                <GuardedCloseConfirm kind={dashboardGuard.confirmKind} canAbort={dashboardGuard.canAbort} onKeep={dashboardGuard.cancelConfirm} onConfirm={dashboardGuard.confirmAndClose} />
            )}
            <CloudPairsEditor
                isOpen={showCloudPairs}
                onClose={() => { setShowCloudPairs(false); void loadConfig(); }}
            />
            {pendingDisableConfirm && (
                <ConfirmOverlay
                    message={t('cloud.disableConfirm')}
                    confirmLabel={t('cloud.disable')}
                    onConfirm={() => { void performDisable(); }}
                    onCancel={() => setPendingDisableConfirm(false)}
                    zClass={MODAL_Z.elevatedConfirm}
                />
            )}
        </div>
    );
};

export default CloudPanel;
