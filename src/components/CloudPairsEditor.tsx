// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * CloudPairsEditor: CRUD dialog for AeroCloud sync pairs (cloud_pairs.json store).
 * Adapted from MultiPathEditor pattern but for full per-pair AeroCloud fields.
 * Separate from AeroSync's MultiPathEditor / PathPair (do not touch AeroSync code).
 */

import React, { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
    X, Plus, Trash2, Folder, Globe, ToggleLeft, ToggleRight, Server,
    Shield, Shrink,
} from 'lucide-react';
import { CloudPathPair, CloudPairsConfig, CloudSyncDirection } from '../types';
import { useTranslation } from '../i18n';
import { logger } from '../utils/logger';
import { loadSavedServerProfiles } from '../utils/serverProfileStore';
import { pickFile } from '../utils/pickPath';
import { useGuardedClose } from '../hooks/useGuardedClose';
import { useInFlight } from '../hooks/useInFlight';
import { useTauriListener } from '../hooks/useTauriListener';
import { GuardedCloseConfirm } from './GuardedCloseConfirm';

const MAX_CLOUD_PAIRS = 32;

interface CloudPairsEditorProps {
    isOpen: boolean;
    onClose: () => void;
}

type VersioningSelectValue =
    | 'disabled'
    | 'trash_can_30'
    | 'trash_can_7'
    | 'trash_can_90'
    | 'simple_5'
    | 'staggered';

function toVersioningSelectValue(strategy: any): VersioningSelectValue {
    if (!strategy || strategy.type === 'disabled') return 'disabled';
    if (strategy.type === 'simple') return 'simple_5';
    if (strategy.type === 'staggered') return 'staggered';
    if (strategy.type === 'trash_can') {
        const d = strategy.max_age_days ?? 30;
        if (d === 7) return 'trash_can_7';
        if (d === 90) return 'trash_can_90';
        return 'trash_can_30';
    }
    return 'trash_can_30';
}

function fromVersioningSelectValue(v: VersioningSelectValue): any {
    switch (v) {
        case 'disabled': return { type: 'disabled' };
        case 'simple_5': return { type: 'simple', max_copies: 5 };
        case 'staggered': return { type: 'staggered' };
        case 'trash_can_7': return { type: 'trash_can', max_age_days: 7 };
        case 'trash_can_90': return { type: 'trash_can', max_age_days: 90 };
        default: return { type: 'trash_can', max_age_days: 30 };
    }
}

function normalizeCompressLevel(value: unknown): number {
    const n = Number(value);
    if (!Number.isFinite(n)) return 3;
    return Math.min(22, Math.max(1, Math.round(n)));
}

function normalizePair(pair: CloudPathPair): CloudPathPair {
    return {
        ...pair,
        compress_enabled: pair.compress_enabled === true,
        compress_level: normalizeCompressLevel(pair.compress_level ?? 3),
    };
}

/**
 * The draft after a reply to a request sent with `sent`: the reply's pairs,
 * with every field the user changed in the draft since the request was sent
 * kept as typed. A pair the reply dropped goes; a pair added to the draft
 * meanwhile stays. A pair moved to another target meanwhile (profile, local
 * folder, protocol or connection parameters) keeps the draft's folder: the
 * folder in the reply was placed for the old target.
 */
export function rebaseDraft(draft: CloudPathPair[], sent: CloudPathPair[], stored: CloudPathPair[]): CloudPathPair[] {
    const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
    const byId = (list: CloudPathPair[], id: string) => list.find(p => p.id === id);
    const rebased = stored.map(reply => {
        const mine = byId(draft, reply.id);
        const asSent = byId(sent, reply.id);
        if (!mine || !asSent) return reply;
        const merged: Record<string, unknown> = { ...reply };
        for (const key of new Set([...Object.keys(mine), ...Object.keys(asSent)])) {
            const typed = (mine as unknown as Record<string, unknown>)[key];
            if (!same(typed, (asSent as unknown as Record<string, unknown>)[key])) merged[key] = typed;
        }
        const target = (p: CloudPathPair) => [p.server_profile, p.server_profile_id ?? null, p.local_path, p.protocol_type, p.connection_params];
        if (!same(target(mine), target(asSent))) merged.remote_path = mine.remote_path;
        return merged as unknown as CloudPathPair;
    });
    const addedMeanwhile = draft.filter(p => !byId(sent, p.id) && !byId(stored, p.id));
    return [...rebased, ...addedMeanwhile];
}

export const CloudPairsEditor: React.FC<CloudPairsEditorProps> = ({ isOpen, onClose }) => {
    const t = useTranslation();
    const [pairs, setPairs] = useState<CloudPathPair[]>([]);
    const [loading, setLoading] = useState(true);
    const [saving, setSaving] = useState(false);
    const [savedServers, setSavedServers] = useState<any[]>([]);
    const [legacyConfig, setLegacyConfig] = useState<any>(null);
    // Set when the pairs file could not be read: the list shown is not the
    // file's content, so no full save may be written over it.
    const [loadError, setLoadError] = useState<string | null>(null);
    const [persistedPairs, setPersistedPairs] = useState<CloudPathPair[]>([]);
    const [saveError, setSaveError] = useState<string | null>(null);
    // A save already sent goes on after a close, and pair edits not yet saved would be lost by one: the backdrop
    // is inert in both cases and the X asks first (Discussion #1527).
    // The date of the last sync is the backend's: a late reply can carry an
    // older one, which is no edit.
    const edited = (list: CloudPathPair[]) => JSON.stringify(list.map(pair => ({ ...pair, last_sync: null })));
    const pairsChanged = !loading && edited(pairs) !== edited(persistedPairs);
    // Add, remove, toggle and the legacy import persist on their own, without
    // Save: they count as busy too, so a stray click cannot close the editor
    // before their result or error shows (Discussion #1527).
    const requests = useInFlight<string>();
    // The opening the editor's state belongs to: every load takes the next
    // number, and so does a close. A reply (the load's, an add, a remove, a
    // toggle, the import, the save, the folder picker) is applied only while
    // the opening that asked is still the current one.
    const opening = useRef(0);
    const guarded = useGuardedClose({ guard: saving || requests.count > 0 ? 'busy' : pairsChanged ? 'dirty' : null, onClose });

    useEffect(() => {
        if (!isOpen) return;
        const handler = (e: KeyboardEvent) => { if (e.key === 'Escape') guarded.requestClose(); };
        window.addEventListener('keydown', handler);
        return () => window.removeEventListener('keydown', handler);
    }, [isOpen, guarded.requestClose]);

    useEffect(() => {
        if (!isOpen) return;
        setLoading(true);
        setSaveError(null);
        // A load from an earlier opening may finish after a later one: only
        // the latest load writes the editor's state.
        const asked = ++opening.current;
        const active = () => asked === opening.current;

        (async () => {
            try {
                // Load pairs
                const cfg = await invoke<CloudPairsConfig>('get_cloud_pairs_config').catch(e => {
                    logger.error('[CloudPairsEditor] get_cloud_pairs_config failed:', e);
                    if (active()) setLoadError(String(e));
                    return null;
                });
                if (!active()) return;
                if (cfg) setLoadError(null);
                // On a failed load both are empty, so the failure itself does
                // not mark the editor dirty.
                const loaded = (cfg?.pairs || []).map(normalizePair);
                setPairs(loaded);
                setPersistedPairs(loaded);

                // Load saved servers for profile picker
                const servers = await loadSavedServerProfiles().catch(() => []);
                if (!active()) return;
                setSavedServers(servers || []);

                // Load legacy for possible import
                const leg = await invoke<any>('get_cloud_config').catch(() => null);
                if (!active()) return;
                if (cfg && leg && leg.enabled && (cfg.pairs || []).length === 0) {
                    setLegacyConfig(leg);
                } else {
                    setLegacyConfig(null);
                }
            } catch (e) {
                logger.error('[CloudPairsEditor] load failed:', e);
                if (!active()) return;
                setLoadError(String(e));
                setPairs([]);
                setPersistedPairs([]);
            } finally {
                if (active()) setLoading(false);
            }
        })();
        return () => { opening.current += 1; };
    }, [isOpen]);

    // A sync that ends while the list is open dates its pair. Only the date is
    // taken in, in the draft and in the list it was read as.
    useTauriListener('cloud_sync_complete', async () => {
        const asked = opening.current;
        const stored = await invoke<CloudPairsConfig>('get_cloud_pairs_config').catch(() => null);
        if (asked !== opening.current) return;
        const dated = (list: CloudPathPair[]) => list.map(pair => ({
            ...pair, last_sync: stored?.pairs.find(now => now.id === pair.id)?.last_sync ?? pair.last_sync,
        }));
        setPairs(dated);
        setPersistedPairs(dated);
    }, [], { enabled: isOpen });

    const handleAdd = async () => {
        // After a failed load an add that also failed would leave a local-only
        // pair that Save may not write: nothing is added until a load succeeds.
        // Nor while it runs: a load that fails after the add was sent clears
        // the list, and the add's local fallback would land on that unknown one.
        if (loading || loadError || pairs.length >= MAX_CLOUD_PAIRS) return;

        // Seed sensible defaults; prefer legacy values if present for first pair UX
        const base = legacyConfig || {};
        const newPair: CloudPathPair = {
            id: (typeof crypto !== 'undefined' && crypto.randomUUID) ? crypto.randomUUID() : `pair-${Date.now()}`,
            name: base.cloud_name || `Pair ${pairs.length + 1}`,
            local_path: base.local_folder || '',
            remote_path: base.remote_folder || '/cloud/',
            enabled: true,
            server_profile: base.server_profile || '',
            server_profile_id: base.server_profile_id ?? null,
            protocol_type: base.protocol_type || 'ftp',
            connection_params: base.connection_params || {},
            sync_direction: (base.sync_direction as CloudSyncDirection) || 'bidirectional',
            preserve_remote_deletes: base.preserve_remote_deletes !== false,
            update_only: base.update_only === true,
            compress_enabled: base.compress_enabled === true,
            compress_level: normalizeCompressLevel(base.compress_level ?? 3),
            conflict_strategy: base.conflict_strategy || 'ask_user',
            versioning_strategy: base.versioning_strategy || { type: 'trash_can', max_age_days: 30 },
            excluded_folders: base.excluded_folders || [],
            exclude_patterns: base.exclude_patterns || [],
            last_sync: null,
        };

        const asked = opening.current;
        const sent = pairs;
        requests.begin(newPair.id);
        try {
            const updated = await invoke<CloudPairsConfig>('add_cloud_pair', { pair: newPair });
            if (asked !== opening.current) return;
            setPairs(current => rebaseDraft(current, sent, updated.pairs || []));
            setPersistedPairs(updated.pairs || []);
            // Clear legacy hint after first real add
            if (legacyConfig) setLegacyConfig(null);
        } catch (e) {
            logger.error('[CloudPairsEditor] add_cloud_pair failed:', e);
            if (asked !== opening.current) return;
            // fallback local add (will save on explicit Save)
            setPairs(prev => [...prev, newPair]);
        } finally {
            requests.end(newPair.id);
        }
    };

    const handleRemove = async (pairId: string) => {
        const asked = opening.current;
        const sent = pairs;
        requests.begin(pairId);
        try {
            const updated = await invoke<CloudPairsConfig>('remove_cloud_pair', { pairId });
            if (asked !== opening.current) return;
            setPairs(current => rebaseDraft(current, sent, updated.pairs || []));
            setPersistedPairs(updated.pairs || []);
        } catch (e) {
            logger.error('[CloudPairsEditor] remove_cloud_pair failed:', e);
            if (asked !== opening.current) return;
            setPairs(prev => prev.filter(p => p.id !== pairId));
        } finally {
            requests.end(pairId);
        }
    };

    const handleToggle = async (pairId: string) => {
        const updated = pairs.map(p =>
            p.id === pairId ? { ...p, enabled: !p.enabled } : p
        );
        setPairs(updated);
        setSaveError(null);
        const asked = opening.current;
        requests.begin(pairId);
        try {
            // persist immediately for toggle (like multi path); the list as
            // read goes with it, so the backend keeps what the file gained
            // since (a folder a sync placed) and returns the list saved.
            const saved = await invoke<CloudPairsConfig>('save_cloud_pairs_config_cmd', {
                config: { pairs: updated, parallel_pairs: false },
                readAs: { pairs: persistedPairs, parallel_pairs: false },
            });
            if (asked !== opening.current) return;
            const stored = (saved.pairs || []).map(normalizePair);
            // Fields typed while the save ran stay as typed.
            setPairs(current => rebaseDraft(current, updated, stored));
            setPersistedPairs(stored);
        } catch (e) {
            logger.error('[CloudPairsEditor] toggle save failed, rolling back:', e);
            if (asked !== opening.current) return;
            setSaveError(String(e));
            // Only the toggle goes back: fields typed meanwhile stay.
            const toggled = updated.find(p => p.id === pairId)?.enabled;
            setPairs(current => current.map(p => p.id === pairId && p.enabled === toggled ? { ...p, enabled: !toggled } : p));
        } finally {
            requests.end(pairId);
        }
    };

    const updatePairField = (pairId: string, field: keyof CloudPathPair, value: any) => {
        setPairs(prev => prev.map(p => p.id === pairId ? { ...p, [field]: value } : p));
    };

    const handleDirectionChange = (pairId: string, dir: CloudSyncDirection) => {
        updatePairField(pairId, 'sync_direction', dir);
    };

    // The saved server is chosen by its id: two may have the same name.
    const handleProfileChange = (pairId: string, serverId: string) => {
        const server = savedServers.find((s: any) => s.id === serverId);
        updatePairField(pairId, 'server_profile', server ? server.name || server.host : '');
        updatePairField(pairId, 'server_profile_id', server?.id ?? null);
        // FIX-1: also capture the real protocol from the saved server so the
        // pair is persisted with correct protocol_type (not default 'ftp').
        // Worker will still defensively resolve, but this makes stored data correct.
        if (server && server.protocol) {
            updatePairField(pairId, 'protocol_type', server.protocol);
        }
    };

    // The saved server a pair shows as chosen. A pair with an id shows that
    // one; one saved before ids were stored shows the server of its name, once
    // its account is known. Any other shows its own name apart from the list,
    // so that a server of the same name can still be chosen.
    const chosenServer = (pair: CloudPathPair) => savedServers.find((s: any) => pair.server_profile_id
        ? s.id === pair.server_profile_id
        : Boolean(pair.account) && (s.name || s.host) === pair.server_profile);

    const handleVersioningChange = (pairId: string, val: VersioningSelectValue) => {
        const strat = fromVersioningSelectValue(val);
        updatePairField(pairId, 'versioning_strategy', strat);
    };

    const handleExcludeTextChange = (pairId: string, text: string) => {
        const arr = text.split('\n').map(l => l.trim()).filter(Boolean);
        updatePairField(pairId, 'exclude_patterns', arr);
    };

    const selectLocalFolder = async (pairId: string) => {
        const asked = opening.current;
        const selected = await pickFile({ directory: true, multiple: false, title: t('cloud.selectPairLocalFolder') });
        if (asked !== opening.current) return;
        if (selected) {
            updatePairField(pairId, 'local_path', selected as string);
        }
    };

    const handleSave = async () => {
        // Save writes the whole pair list: sent while an add, remove or
        // toggle is still in flight it would revert that change on disk.
        if (requests.count > 0) return;
        const asked = opening.current;
        setSaving(true);
        setSaveError(null);
        try {
            await invoke('save_cloud_pairs_config_cmd', {
                config: { pairs, parallel_pairs: false },
                readAs: { pairs: persistedPairs, parallel_pairs: false },
            });
            if (asked !== opening.current) return;
            onClose();
        } catch (e) {
            logger.error('[CloudPairsEditor] save failed:', e);
            // Kept open with the draft, and the reason shown: a list that
            // moved since it was opened is not saved by clicking again.
            if (asked === opening.current) setSaveError(String(e));
        } finally {
            setSaving(false);
        }
    };

    const handleImportLegacy = async () => {
        if (!legacyConfig || loading || loadError) return;
        const imported: CloudPathPair = {
            id: (typeof crypto !== 'undefined' && crypto.randomUUID) ? crypto.randomUUID() : `legacy-${Date.now()}`,
            name: legacyConfig.cloud_name || 'Primary (imported)',
            local_path: legacyConfig.local_folder || '',
            remote_path: legacyConfig.remote_folder || '/',
            enabled: true,
            server_profile: legacyConfig.server_profile || '',
            server_profile_id: legacyConfig.server_profile_id ?? null,
            protocol_type: legacyConfig.protocol_type || 'ftp',
            connection_params: legacyConfig.connection_params || {},
            sync_direction: (legacyConfig.sync_direction as CloudSyncDirection) || 'bidirectional',
            preserve_remote_deletes: legacyConfig.preserve_remote_deletes !== false,
            update_only: legacyConfig.update_only === true,
            compress_enabled: legacyConfig.compress_enabled === true,
            compress_level: normalizeCompressLevel(legacyConfig.compress_level ?? 3),
            conflict_strategy: legacyConfig.conflict_strategy || 'ask_user',
            versioning_strategy: legacyConfig.versioning_strategy || { type: 'trash_can', max_age_days: 30 },
            excluded_folders: legacyConfig.excluded_folders || [],
            exclude_patterns: legacyConfig.exclude_patterns || [],
            last_sync: legacyConfig.last_sync || null,
        };
        const asked = opening.current;
        requests.begin(imported.id);
        try {
            const updated = await invoke<CloudPairsConfig>('add_cloud_pair', { pair: imported });
            if (asked !== opening.current) return;
            setPairs(updated.pairs || []);
            setPersistedPairs(updated.pairs || []);
            setLegacyConfig(null);
        } catch (e) {
            logger.error('[CloudPairsEditor] import legacy failed:', e);
            if (asked !== opening.current) return;
            setPairs(prev => [...prev, imported]);
            setLegacyConfig(null);
        } finally {
            requests.end(imported.id);
        }
    };

    if (!isOpen) return null;

    return (
        <div className="fixed inset-0 bg-black/60 z-[9999] flex items-center justify-center p-4" onClick={guarded.onBackdropClick} role="dialog" aria-modal="true" aria-label={t('cloud.pairsEditorLabel')}>
            <div
                className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl w-full max-w-3xl max-h-[85vh] flex flex-col animate-scale-in"
                onClick={e => e.stopPropagation()}
            >
                {/* Header */}
                <div className="flex items-center justify-between px-5 py-4 border-b border-gray-200 dark:border-gray-700">
                    <div className="flex items-center gap-2">
                        <Server size={18} className="text-cyan-500" />
                        <h3 className="font-semibold text-sm">{t('cloud.pairsTitle') || 'AeroCloud Pairs'}</h3>
                        <span className="text-xs px-2 py-0.5 rounded bg-cyan-500/10 text-cyan-600 dark:text-cyan-400">{pairs.length} / {MAX_CLOUD_PAIRS}</span>
                    </div>
                    <button onClick={guarded.requestClose} className="text-gray-400 hover:text-gray-200">
                        <X size={18} />
                    </button>
                </div>

                {loadError && (
                    <div role="alert" className="mx-5 mt-3 p-3 bg-red-50 dark:bg-red-900/20 border border-red-200 dark:border-red-700 rounded text-xs text-red-700 dark:text-red-300 break-words">
                        {t('common.settingsLoadFailed', { error: loadError })}
                    </div>
                )}

                {saveError && (
                    <div role="alert" className="mx-5 mt-3 p-3 bg-red-50 dark:bg-red-900/20 border border-red-200 dark:border-red-700 rounded text-xs text-red-700 dark:text-red-300 break-words">
                        {t('common.saveFailed', { error: saveError })}
                    </div>
                )}

                {/* Legacy import banner */}
                {/* An offer from an earlier load stays hidden until this one
                    confirms the list is empty. */}
                {legacyConfig && !loading && loadError === null && pairs.length === 0 && (
                    <div className="mx-5 mt-3 p-3 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-700 rounded text-xs flex items-center justify-between">
                        <span>{t('cloud.importLegacyHint') || 'Import your existing single AeroCloud config as the first pair (keeps back-compat).'}</span>
                        <button
                            onClick={handleImportLegacy}
                            className="px-3 py-1 bg-amber-500 hover:bg-amber-600 text-white rounded text-xs"
                        >
                            {t('cloud.importLegacy') || 'Import current as pair'}
                        </button>
                    </div>
                )}

                {/* Content */}
                <div className="flex-1 overflow-y-auto px-5 py-4 space-y-3">
                    {loading ? (
                        <div className="text-center text-gray-400 py-8 text-sm">{t('common.loading')}</div>
                    ) : pairs.length === 0 && !loadError ? (
                        <div className="text-center text-gray-400 py-8 text-sm space-y-2">
                            <div>{t('cloud.pairsEmpty') || 'No AeroCloud pairs configured yet.'}</div>
                            <div className="text-xs">{t('cloud.pairsEmptyHint') || 'Add pairs for independent syncs (each with own profile, direction, excludes).'}</div>
                        </div>
                    ) : (
                        pairs.map((pair, idx) => {
                            const vSel = toVersioningSelectValue(pair.versioning_strategy);
                            const excludeText = (pair.exclude_patterns || []).join('\n');
                            const server = chosenServer(pair);
                            return (
                                <div
                                    key={pair.id}
                                    className={`p-3 rounded-lg border ${pair.enabled ? 'border-gray-300 dark:border-gray-600' : 'border-gray-200 dark:border-gray-700 opacity-60'}`}
                                >
                                    <div className="flex items-center justify-between mb-2">
                                        <input
                                            className="text-sm font-medium bg-transparent border-b border-transparent hover:border-gray-400 focus:border-cyan-500 outline-none px-1 py-0.5 w-64"
                                            value={pair.name}
                                            onChange={e => updatePairField(pair.id, 'name', e.target.value)}
                                            placeholder={t('cloud.pairNamePlaceholder') || 'Pair name'}
                                            spellCheck={false}
                                        />
                                        <div className="flex items-center gap-2">
                                            <button
                                                onClick={() => handleToggle(pair.id)}
                                                className="text-gray-400 hover:text-gray-200"
                                                title={pair.enabled ? t('cloud.disable') : t('cloud.enable')}
                                            >
                                                {pair.enabled
                                                    ? <ToggleRight size={18} className="text-green-500" />
                                                    : <ToggleLeft size={18} />}
                                            </button>
                                            <button
                                                onClick={() => handleRemove(pair.id)}
                                                className="text-gray-400 hover:text-red-400"
                                                title={t('common.delete') || 'Remove'}
                                            >
                                                <Trash2 size={14} />
                                            </button>
                                        </div>
                                    </div>

                                    {/* Paths */}
                                    <div className="grid grid-cols-1 md:grid-cols-2 gap-2 mb-2">
                                        <div className="flex items-center gap-2">
                                            <Folder size={14} className="text-gray-400" />
                                            <input
                                                className="flex-1 text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1 font-mono"
                                                value={pair.local_path}
                                                onChange={e => updatePairField(pair.id, 'local_path', e.target.value)}
                                                placeholder="/local/path"
                                                spellCheck={false}
                                            />
                                            <button onClick={() => selectLocalFolder(pair.id)} className="text-xs px-2 py-1 bg-gray-200 dark:bg-gray-600 rounded hover:bg-gray-300 dark:hover:bg-gray-500">...</button>
                                        </div>
                                        <div className="flex items-center gap-2">
                                            <Globe size={14} className="text-gray-400" />
                                            <input
                                                className="flex-1 text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1 font-mono"
                                                value={pair.remote_path}
                                                onChange={e => updatePairField(pair.id, 'remote_path', e.target.value)}
                                                placeholder="/remote/"
                                                spellCheck={false}
                                            />
                                        </div>
                                    </div>

                                    {/* Profile + Direction + Preserve */}
                                    <div className="grid grid-cols-1 md:grid-cols-3 gap-2 mb-2">
                                        <div>
                                            <label className="block text-[10px] text-gray-500 mb-0.5">{t('cloud.serverProfile') || 'Server Profile'}</label>
                                            <select
                                                value={server?.id ?? pair.server_profile}
                                                onChange={e => handleProfileChange(pair.id, e.target.value)}
                                                className="w-full text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1"
                                            >
                                                <option value="">{t('cloud.selectServer') || 'Select saved server...'}</option>
                                                {!server && pair.server_profile && (
                                                    <option value={pair.server_profile}>{pair.server_profile}</option>
                                                )}
                                                {savedServers.map(s => (
                                                    <option key={s.id} value={s.id}>{s.name || s.host}</option>
                                                ))}
                                            </select>
                                        </div>

                                        <div>
                                            <label className="block text-[10px] text-gray-500 mb-0.5">{t('cloud.syncDirection') || 'Direction'}</label>
                                            <select
                                                value={pair.sync_direction}
                                                onChange={e => handleDirectionChange(pair.id, e.target.value as CloudSyncDirection)}
                                                className="w-full text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1"
                                            >
                                                <option value="bidirectional">{t('cloud.directionBidirectional') || 'Send & Receive'}</option>
                                                <option value="local_to_remote">{t('cloud.directionSendOnly') || 'Send Only'}</option>
                                                <option value="remote_to_local">{t('cloud.directionReceiveOnly') || 'Receive Only'}</option>
                                            </select>
                                        </div>

                                        <div className="flex items-end">
                                            <label className="flex items-center gap-2 text-xs cursor-pointer select-none">
                                                <input
                                                    type="checkbox"
                                                    checked={!!pair.preserve_remote_deletes}
                                                    onChange={e => updatePairField(pair.id, 'preserve_remote_deletes', e.target.checked)}
                                                />
                                                <span className="inline-flex items-center gap-1">
                                                    <Shield size={12} /> {t('cloud.preserveRemoteDeletes') || 'Preserve deletes (additive)'}
                                                </span>
                                            </label>
                                        </div>
                                    </div>

                                    <div className="grid grid-cols-1 md:grid-cols-2 gap-2 mb-2">
                                        <label className="flex items-center gap-2 text-xs cursor-pointer select-none bg-gray-100 dark:bg-gray-700 rounded px-2 py-1.5">
                                            <input
                                                type="checkbox"
                                                checked={pair.compress_enabled === true}
                                                onChange={e => updatePairField(pair.id, 'compress_enabled', e.target.checked)}
                                            />
                                            <span className="inline-flex items-center gap-1 min-w-0">
                                                <Shrink size={12} /> <span className="truncate">{t('settings.aerocloudCompress') || 'AeroCompress'}</span>
                                            </span>
                                        </label>

                                        <label className="flex items-center gap-2 text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1.5">
                                            <span className="inline-flex items-center gap-1 text-gray-500 dark:text-gray-400 min-w-0">
                                                <Shrink size={12} /> <span className="truncate">{t('settings.aerocloudCompressLevel') || 'Compression level'}</span>
                                            </span>
                                            <input
                                                type="number"
                                                min={1}
                                                max={22}
                                                step={1}
                                                disabled={pair.compress_enabled !== true}
                                                className="w-16 text-xs bg-white dark:bg-gray-800 rounded px-2 py-1 tabular-nums disabled:opacity-50"
                                                value={normalizeCompressLevel(pair.compress_level ?? 3)}
                                                onChange={e => updatePairField(pair.id, 'compress_level', normalizeCompressLevel(e.target.value))}
                                            />
                                        </label>
                                    </div>

                                    {pair.sync_direction !== 'bidirectional' && (
                                        <div className="mb-2">
                                            <label className="flex items-center gap-2 text-xs">
                                                <input type="checkbox" checked={pair.update_only === true}
                                                    onChange={event => updatePairField(pair.id, 'update_only', event.target.checked)} />
                                                {t('aerosync.updateOnly')}
                                            </label>
                                            <p className="mt-1 text-[10px] text-gray-500 dark:text-gray-400">{t('cloud.updateOnlyHint')}</p>
                                        </div>
                                    )}

                                    {/* Advanced: conflict + versioning + excludes */}
                                    <div className="pt-2 border-t border-gray-200 dark:border-gray-700 grid grid-cols-1 md:grid-cols-2 gap-2">
                                        <div>
                                            <label className="block text-[10px] text-gray-500 mb-0.5">{t('cloud.conflictStrategy') || 'Conflicts'}</label>
                                            <select
                                                value={pair.conflict_strategy || 'ask_user'}
                                                disabled={pair.update_only === true && pair.sync_direction !== 'bidirectional'}
                                                onChange={e => updatePairField(pair.id, 'conflict_strategy', e.target.value)}
                                                className="w-full text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1"
                                            >
                                                <option value="ask_user">{t('cloud.conflictAskUser') || 'Ask me'}</option>
                                                <option value="keep_both">{t('cloud.conflictKeepBoth') || 'Keep both'}</option>
                                                <option value="prefer_local">{t('cloud.conflictPreferLocal') || 'Prefer local'}</option>
                                                <option value="prefer_remote">{t('cloud.conflictPreferRemote') || 'Prefer remote'}</option>
                                                <option value="prefer_newer">{t('cloud.conflictPreferNewer') || 'Prefer newer'}</option>
                                            </select>
                                        </div>

                                        <div>
                                            <label className="block text-[10px] text-gray-500 mb-0.5">{t('cloud.versioningStrategy') || 'Versioning'}</label>
                                            <select
                                                value={vSel}
                                                onChange={e => handleVersioningChange(pair.id, e.target.value as VersioningSelectValue)}
                                                className="w-full text-xs bg-gray-100 dark:bg-gray-700 rounded px-2 py-1"
                                            >
                                                <option value="disabled">{t('cloud.versioningDisabled') || 'Disabled'}</option>
                                                <option value="trash_can_30">{t('cloud.versioningTrashCan') || 'Trash (30d)'}</option>
                                                <option value="trash_can_7">{t('cloud.versioningTrashCan7') || 'Trash (7d)'}</option>
                                                <option value="trash_can_90">{t('cloud.versioningTrashCan90') || 'Trash (90d)'}</option>
                                                <option value="simple_5">{t('cloud.versioningSimple') || 'Simple 5'}</option>
                                                <option value="staggered">{t('cloud.versioningStaggered') || 'Staggered'}</option>
                                            </select>
                                        </div>

                                        <div className="md:col-span-2">
                                            <label className="block text-[10px] text-gray-500 mb-0.5">{t('cloud.excludePatterns') || 'Exclude patterns'} <span className="text-gray-400">{t('cloud.onePerLineHint')}</span></label>
                                            <textarea
                                                className="w-full text-xs font-mono bg-gray-100 dark:bg-gray-700 rounded px-2 py-1 h-16"
                                                value={excludeText}
                                                onChange={e => handleExcludeTextChange(pair.id, e.target.value)}
                                                placeholder="node_modules&#10;.git&#10;*.tmp"
                                            />
                                        </div>
                                    </div>

                                    <div className="text-[10px] text-gray-400 mt-1">
                                        {pair.last_sync ? `${t('cloud.lastSync') || 'Last'}: ${new Date(pair.last_sync).toLocaleString()}` : (t('cloud.neverSynced') || 'Never synced')}
                                    </div>
                                </div>
                            );
                        })
                    )}
                </div>

                {/* Footer */}
                <div className="flex items-center justify-between px-5 py-3 border-t border-gray-200 dark:border-gray-700">
                    <button
                        className="flex items-center gap-1 text-xs px-3 py-1.5 rounded-lg bg-cyan-500/15 text-cyan-400 border border-cyan-500/25 hover:bg-cyan-500/25 disabled:opacity-40"
                        onClick={handleAdd}
                        disabled={loading || loadError !== null || pairs.length >= MAX_CLOUD_PAIRS}
                    >
                        <Plus size={12} /> {t('cloud.pairsAdd') || 'Add pair'}
                    </button>
                    <div className="flex items-center gap-2">
                        <button
                            className="text-xs px-4 py-1.5 rounded-lg bg-gray-200 dark:bg-gray-700 hover:bg-gray-300 dark:hover:bg-gray-600"
                            onClick={guarded.requestClose}
                            disabled={saving}
                        >
                            {t('common.cancel')}
                        </button>
                        <button
                            className="text-xs px-4 py-1.5 rounded-lg bg-cyan-500 text-white hover:bg-cyan-600 disabled:opacity-50"
                            onClick={handleSave}
                            disabled={saving || loading || loadError !== null || requests.count > 0}
                        >
                            {saving ? (t('common.saving')) : t('common.save')}
                        </button>
                    </div>
                </div>
            </div>
            {guarded.confirmOpen && guarded.confirmKind && (
              <GuardedCloseConfirm kind={guarded.confirmKind} canAbort={guarded.canAbort} onKeep={guarded.cancelConfirm} onConfirm={guarded.confirmAndClose} />
            )}
        </div>
    );
};

export default CloudPairsEditor;
