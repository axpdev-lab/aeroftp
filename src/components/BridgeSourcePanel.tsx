// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useState, useEffect, useMemo, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { pickFile, pickSave } from '../utils/pickPath';
import {
    Upload, Download, AlertCircle, CheckCircle2, Lock, RefreshCw,
    FolderInput, Shield, Info,
} from 'lucide-react';
import { ServerProfile, shownUsername } from '../types';
import { useTranslation } from '../i18n';
import { Checkbox } from './ui/Checkbox';
import { BridgeSourceDescriptor, BridgeSourceMeta } from './bridge/bridgeSources';
import { detectBridgeConfigBounded } from '../hooks/useDetectedBridgeConfigs';
import { bridgeProfileKey, commitImportedServersForScan, createScanSettler, importedServerProfile, type ImportedServer } from './bridge/bridgeImportCommit';
import { ServerChecklistNoMatch, ServerChecklistSearch, ServerChecklistSummary, SelectShownButton, useServerChecklistFilter } from './ServerChecklistFilter';
import { ImportSecurityReview, keptRelaxationId, type ImportedSecurity } from './ImportSecurityReview';
import { securityRelaxations } from '../utils/profileSecurity';
import { ImportSuccessOverlay, type ImportCounts } from './ImportSuccessOverlay';

interface BridgeImportResult {
    servers: ImportedServer[];
    skipped: Array<{ name: string; reason: string }>;
    /** Imported without everything they carried, e.g. a password that did not reveal. */
    warnings?: Array<{ name: string; reason: string }>;
    /** Stored profiles whose options turned a security check off (#1506 Requested 198). */
    security?: ImportedSecurity[];
    sourcePath: string | null;
    totalRemotes: number;
    /** The account the scan wrote its secrets into (`null`: the legacy store). */
    scanUserId?: number | null;
    /** The scan that stored them, settled once the panel is done with it. */
    scanId?: string;
}

interface BridgeExportResult {
    exported: number;
    total: number;
    skipped: Array<{ name: string; reason: string }>;
    warnings: Array<{ name: string; reason: string }>;
}

export const matchBridgeSecurityEntries = (
    servers: ReadonlyArray<{ id: string; fileIndex?: number }>,
    entries: ReadonlyArray<ImportedSecurity>,
    selectedIds: ReadonlySet<string>,
): ImportedSecurity[] =>
    entries.filter(entry => {
        const server = servers.find((s, idx) => (s.fileIndex ?? idx) === entry.fileIndex);
        return server ? selectedIds.has(server.id) : false;
    });

export const resolveBridgeRowFileIndex = (
    server: { fileIndex?: number },
    position: number,
): number => server.fileIndex ?? position;

export const shouldAutoCloseBridgeExport = (
    r: Pick<BridgeExportResult, 'skipped' | 'warnings'>,
): boolean => r.skipped.length === 0 && (r.warnings?.length ?? 0) === 0;

interface Props {
    source: BridgeSourceDescriptor;
    direction: 'import' | 'export';
    servers: ServerProfile[];
    /** The account the `servers` list was read under, captured in that read.
     *  Sent with the export so the backend refuses it (ACCOUNT_CHANGED, no
     *  file) when the active account changed since. Null/undefined for a
     *  pre-multi-user legacy list. */
    accountId?: number | null;
    existingServerKeys: Set<string>;
    onImport: (servers: ServerProfile[], expectedUserId?: number | null, removeKeys?: ReadonlySet<string>) => void | Promise<void>;
    onClose: () => void;
    onBack: () => void;
    /** A profile file dragged onto the import dialog and identified as
     *  this source. When set, skip auto-detect/browse and scan it
     *  directly so drag-and-drop lands straight on the preview. */
    presetFilePath?: string;
}

const DEFAULT_EXPORT_NAME: Record<string, string> = {
    aws: 'credentials', ssh: 'config', mc: 'config', s3cmd: 's3cmd',
    cyberduck: 'bookmark', lftp: 'lftp', putty: 'putty-sessions',
    mobaxterm: 'MobaXterm', dreamweaver: 'site', kopia: 'repository',
    duplicacy: 'preferences', restic: 'restic-env',
};

export const BridgeSourcePanel: React.FC<Props> = ({
    source, direction, servers, accountId, existingServerKeys, onImport, onClose, onBack,
    presetFilePath,
}) => {
    const t = useTranslation();
    const app = source.label;

    const [meta, setMeta] = useState<BridgeSourceMeta | null>(null);
    const [loading, setLoading] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [success, setSuccess] = useState<string | null>(null);
    // The counts of a confirmed import, shown in the success overlay for a
    // short pause before the dialog closes itself.
    const [importSummary, setImportSummary] = useState<ImportCounts | null>(null);

    // import state
    const [detectedPath, setDetectedPath] = useState<string | null>(null);
    const [result, setResult] = useState<BridgeImportResult | null>(null);
    const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
    // The preview on screen was confirmed: its selection and its confirm are
    // closed (see `confirmImport`), until a new scan replaces it.
    const [committed, setCommitted] = useState(false);
    // The account the last scan wrote its secrets into; the commit is bound to
    // it. `undefined` means the scan could not read an owner (locked vault):
    // unknown, NOT a confirmed legacy (null), so a later unlock + rescan does
    // not trip a false account-changed refusal.
    const [scanUserId, setScanUserId] = useState<number | null | undefined>(undefined);
    const [keptRelaxed, setKeptRelaxed] = useState<Set<string>>(() => new Set());

    // export state
    const [includeCredentials, setIncludeCredentials] = useState(true);
    const [exportSelectedIds, setExportSelectedIds] = useState<Set<string>>(new Set());
    const [exportResult, setExportResult] = useState<BridgeExportResult | null>(null);

    useEffect(() => {
        invoke<BridgeSourceMeta>('bridge_source_meta', { source: source.id })
            .then(setMeta)
            .catch(e => setError(String(e)));
    }, [source.id]);

    // Auto-detect the config file for imports. Skipped when a dropped
    // file was already identified for this source (presetFilePath wins).
    useEffect(() => {
        if (direction === 'import' && detectedPath === null && !presetFilePath) {
            // Bounded, and served from the picker's sweep when that already
            // knows the answer. An unbounded probe left this panel on an
            // eternal "Detecting..." spinner whenever the backend call did not
            // come back, with the browse button unreachable behind it.
            void detectBridgeConfigBounded(source.id).then(setDetectedPath);
        }
    }, [direction, source.id, detectedPath, presetFilePath]);

    const presetHandledRef = useRef<string | null>(null);
    // `loading` disables the button, but a second click can still fire from the
    // render that has not seen the state update yet. The ref closes that window.
    const committingRef = useRef(false);
    // The delayed close after a success. A later export clears it: an earlier
    // export's timer would otherwise close the panel over the skipped-profile
    // reasons the later one stays open to show.
    const closeTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
    const cancelDelayedClose = () => {
        if (closeTimerRef.current !== null) clearTimeout(closeTimerRef.current);
        closeTimerRef.current = null;
    };
    useEffect(() => cancelDelayedClose, []);
    // What a scan stored for profiles the panel never saves goes when the panel
    // is done with the scan: confirmed, scanned again or closed. Opening the
    // import side also settles what a window closed by a crash left.
    const [scans] = useState(() => createScanSettler(scanId => invoke('settle_bridge_import', { scanId })));
    useEffect(() => {
        if (direction !== 'import') return;
        void scans.open();
        return () => { void scans.close(); };
    }, [direction, scans]);

    // Pre-select exportable profiles (protocol supported by the target).
    const supported = meta?.supportedProtocols ?? [];
    const exportable = useMemo(
        () => servers.filter(s => supported.includes(s.protocol || 'ftp')),
        [servers, supported],
    );
    useEffect(() => {
        if (direction === 'export' && meta) {
            setExportSelectedIds(new Set(exportable.map(s => s.id)));
        }
    }, [direction, meta, exportable]);

    // Filters of the two checklists (import preview, export). "Select all"
    // acts on the selectable rows on screen; the selection survives filtering.
    const importRows = useMemo(() => result?.servers ?? [], [result]);
    const importFilter = useServerChecklistFilter(importRows);
    const importAllIds = useMemo(() => importRows.map(s => s.id), [importRows]);
    const importShownIds = useMemo(() => importFilter.visible.map(s => s.id), [importFilter.visible]);
    const allSecurityEntries = useMemo<ImportedSecurity[]>(() => {
        if (!result) return [];
        if (result.security && result.security.length > 0) return result.security;
        return result.servers.flatMap((s, fileIndex) => {
            const reset = securityRelaxations({
                host: s.relaxedHost ?? s.host,
                port: s.port,
                providerId: s.providerId,
                protocol: s.protocol,
                options: (s.relaxedOptions ?? s.options) ?? null,
            });
            return reset.length > 0
                ? [{ fileIndex, name: s.name || s.host, reset, kept: [] }]
                : [];
        });
    }, [result]);
    const selectedSecurityEntries = useMemo(
        () => matchBridgeSecurityEntries(result?.servers ?? [], allSecurityEntries, selectedIds),
        [allSecurityEntries, result, selectedIds],
    );
    const exportFilter = useServerChecklistFilter(servers);
    const exportableIds = useMemo(() => exportable.map(s => s.id), [exportable]);
    const exportShownIds = useMemo(() => {
        const ok = new Set(exportableIds);
        return exportFilter.visible.filter(s => ok.has(s.id)).map(s => s.id);
    }, [exportFilter.visible, exportableIds]);

    const secretNote = () => {
        if (!meta) return null;
        const k = meta.secretPolicy === 'full' ? 'settings.bridgeSecretFull'
            : meta.secretPolicy === 'limited' ? 'settings.bridgeSecretLimited'
            : 'settings.bridgeSecretMetadata';
        const tone = meta.secretPolicy === 'full'
            ? 'bg-green-50 dark:bg-green-900/20 border-green-200 dark:border-green-800 text-green-700 dark:text-green-300'
            : meta.secretPolicy === 'limited'
            ? 'bg-amber-50 dark:bg-amber-900/20 border-amber-200 dark:border-amber-800 text-amber-700 dark:text-amber-300'
            : 'bg-blue-50 dark:bg-blue-900/20 border-blue-200 dark:border-blue-800 text-blue-700 dark:text-blue-300';
        return (
            <div className={`flex items-start gap-2 p-3 border rounded-lg ${tone}`}>
                {meta.secretPolicy === 'full'
                    ? <Shield size={16} className="mt-0.5 flex-shrink-0" />
                    : <Info size={16} className="mt-0.5 flex-shrink-0" />}
                <div className="text-xs">{t(k).replace('{app}', app)}</div>
            </div>
        );
    };

    // ---- Import ----

    const runScan = async (filePath: string) => {
        if (!filePath) return;
        // Taken before the first await: of two files dropped in a row, the
        // one dropped last owns the preview, and the other scan is settled.
        const request = scans.begin();
        setLoading(true);
        setError(null);
        setResult(null);
        setImportSummary(null);
        setKeptRelaxed(new Set());
        await scans.release();
        let latest = true;
        try {
            const r = await scans.latest(request, () => invoke<BridgeImportResult>('import_bridge_config', {
                source: source.id, filePath,
            }));
            // Overtaken by a later scan, which owns the panel state now.
            if (r === null) { latest = false; return; }
            setCommitted(false);
            setResult(r);
            setScanUserId(r.scanUserId);
            setSelectedIds(new Set(r.servers.map(s => s.id)));
        } catch (e) {
            setError(String(e));
        } finally {
            if (latest) setLoading(false);
        }
    };

    // Drag-and-drop entry point: a file identified as this source is
    // scanned directly, skipping detect/browse. Guarded so it runs once
    // per dropped path.
    useEffect(() => {
        if (
            direction === 'import' &&
            presetFilePath &&
            presetHandledRef.current !== presetFilePath
        ) {
            presetHandledRef.current = presetFilePath;
            setDetectedPath(presetFilePath);
            void runScan(presetFilePath);
        }
        // runScan is a stable closure over source.id for this panel.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [direction, presetFilePath]);

    const browse = async () => {
        const exts = meta?.importExtensions?.length ? meta.importExtensions : ['*'];
        const filePath = await pickFile({
            title: t('settings.bridgeSelectConfig').replace('{app}', app),
            filters: [
                { name: meta?.importFilterName || app, extensions: exts },
                { name: 'All Files', extensions: ['*'] },
            ],
            multiple: false,
        });
        if (!filePath || typeof filePath !== 'string') return;
        setDetectedPath(filePath);
        await runScan(filePath);
    };

    const confirmImport = async () => {
        if (!result) return;
        const selected: ServerProfile[] = result.servers
            .map((s, idx) => ({ s, fileIndex: resolveBridgeRowFileIndex(s, idx) }))
            .filter(({ s }) => selectedIds.has(s.id))
            .map(({ s, fileIndex }) => {
                const entry = allSecurityEntries.find(e => e.fileIndex === fileIndex);
                const relaxations = entry ? [...entry.reset, ...entry.kept] : [];
                const keep = relaxations
                    .filter(r => keptRelaxed.has(keptRelaxationId(fileIndex, r.key)))
                    .map(r => r.key);
                return importedServerProfile(s, keep);
            });
        // A preview confirmed once is settled at once: what its scan wrote for
        // the profiles left out is gone, so a second confirm of the same
        // preview would save those profiles without their secrets.
        if (selected.length === 0 || committingRef.current || scans.isCommitted()) return;
        // The commit is not idempotent: onImport appends to the persisted list
        // and existingServerKeys still holds the pre-import snapshot, so a
        // second click while the first is in flight writes the same profiles
        // twice. Hold the button for the whole round trip.
        committingRef.current = true;
        setLoading(true);
        try {
            // Closing the panel meanwhile settles the scan only once the
            // profiles are saved, so their secrets stay.
            const outcome = await scans.confirming(
                () => commitImportedServersForScan(selected, existingServerKeys, scanUserId, onImport),
            );
            if (outcome.error) { setError(t(outcome.error.key, outcome.error.params)); return; }
            // A newer scan that landed during the save owns the preview now:
            // this commit is not its, so nothing is marked, released or
            // announced for it.
            if (!scans.markCommitted()) return;
            await scans.release();
            if (!scans.isCommitted()) return;
            setCommitted(true);
            const parts: string[] = [];
            if (outcome.added > 0) parts.push(t('settings.importSuccess').replace('{count}', String(outcome.added)));
            if (outcome.updated > 0) parts.push(t('settings.serversUpdated').replace('{count}', String(outcome.updated)));
            setSuccess(parts.join(', '));
            cancelDelayedClose();
            // The overlay auto-closes the dialog, so it mounts only when there
            // is nothing to read first: a scan that warned (e.g. a password
            // that did not reveal) keeps its warnings list visible, with no
            // auto-close (CodeRabbit Minor on #1641).
            if ((result.warnings ?? []).length === 0) {
                // Show the real counts (added / not selected or skipped /
                // replaced) for a short pause; the overlay closes the dialog.
                setImportSummary({
                    imported: outcome.added,
                    skipped: result.skipped.length + (result.servers.length - selected.length),
                    overwritten: outcome.updated,
                });
            }
        } finally {
            committingRef.current = false;
            setLoading(false);
        }
    };

    const selectImport: React.Dispatch<React.SetStateAction<Set<string>>> = next => {
        if (!committed) setSelectedIds(next);
    };

    const toggle = (id: string, set: React.Dispatch<React.SetStateAction<Set<string>>>) =>
        set(prev => {
            const next = new Set(prev);
            if (next.has(id)) next.delete(id); else next.add(id);
            return next;
        });

    // ---- Export ----

    const runExport = async () => {
        cancelDelayedClose();
        const chosen = exportable.filter(s => exportSelectedIds.has(s.id));
        if (chosen.length === 0) return;
        const ext = meta?.exportExt || 'txt';
        const filePath = await pickSave({
            title: t('settings.bridgeExportTitle').replace('{app}', app),
            filters: [{ name: meta?.exportLabel || app, extensions: [ext] }],
            defaultPath: `${DEFAULT_EXPORT_NAME[source.id] || source.id}.${ext}`,
        });
        if (!filePath) return;
        setLoading(true);
        setError(null);
        try {
            const r = await invoke<BridgeExportResult>('export_bridge_config', {
                source: source.id,
                serversJson: JSON.stringify(chosen),
                includeCredentials,
                filePath,
                // The account the list was read under: the backend refuses the
                // export (ACCOUNT_CHANGED, no file written) when the active
                // account changed since that read.
                accountId: accountId ?? null,
            });
            setExportResult(r);
            setSuccess(t('settings.bridgeExportSuccess').replace('{count}', String(r.exported)));
            // Stay open when something was skipped or warned (e.g. AWS side-file
            // manual merge), so the operator can read the message before closing.
            if (shouldAutoCloseBridgeExport(r)) closeTimerRef.current = setTimeout(() => onClose(), 2500);
        } catch (e) {
            setError(String(e));
        } finally {
            setLoading(false);
        }
    };

    const backBtn = (
        <button onClick={onBack} className="px-4 py-2 text-sm border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700">
            {t('common.back')}
        </button>
    );
    const alerts = (
        <>
            {error && <div className="text-red-500 text-sm flex items-center gap-2"><AlertCircle size={14} />{error}</div>}
            {success && <div className="text-green-500 text-sm flex items-center gap-2"><CheckCircle2 size={14} />{success}</div>}
        </>
    );

    if (direction === 'import') {
        return (
            <div className="space-y-4">
                {importSummary && (
                    <ImportSuccessOverlay
                        counts={importSummary}
                        onDone={() => {
                            setImportSummary(null);
                            onClose();
                        }}
                    />
                )}
                {secretNote()}
                {!result ? (
                    detectedPath === null ? (
                        <div className="flex items-center justify-center py-6">
                            <RefreshCw size={20} className="animate-spin text-gray-400" />
                            <span className="ml-2 text-sm text-gray-500">{t('settings.bridgeDetecting')}</span>
                        </div>
                    ) : (
                        <div className="space-y-3">
                            {detectedPath ? (
                                <div className="p-3 bg-gray-50 dark:bg-gray-700/50 border border-gray-200 dark:border-gray-600 rounded-lg">
                                    <div className="text-xs text-gray-500 dark:text-gray-400 mb-1">{t('settings.bridgeConfigFound')}</div>
                                    <div className="text-sm font-mono truncate" title={detectedPath}>{detectedPath}</div>
                                </div>
                            ) : (
                                <div className="p-3 bg-blue-50 dark:bg-blue-900/20 border border-blue-200 dark:border-blue-800 rounded-lg">
                                    <div className="text-sm text-blue-700 dark:text-blue-300 flex items-center gap-2">
                                        <AlertCircle size={14} />{t('settings.bridgeNotFound')}
                                    </div>
                                    <div className="text-xs text-blue-600 dark:text-blue-400 mt-1">{t('settings.bridgeNotFoundHint')}</div>
                                </div>
                            )}
                            <div className="flex gap-2">
                                {detectedPath && (
                                    <button
                                        onClick={() => runScan(detectedPath)}
                                        disabled={loading}
                                        className="flex-1 px-4 py-2 text-sm bg-cyan-600 text-white rounded-lg hover:bg-cyan-700 disabled:opacity-50 flex items-center justify-center gap-2"
                                    >
                                        {loading ? <span className="animate-spin w-4 h-4 border-2 border-white border-t-transparent rounded-full" /> : <FolderInput size={16} />}
                                        {loading ? t('settings.bridgeScanning') : t('settings.bridgeScanConfig')}
                                    </button>
                                )}
                                <button
                                    onClick={browse}
                                    disabled={loading}
                                    className={`px-4 py-2 text-sm rounded-lg disabled:opacity-50 ${detectedPath ? 'border border-gray-300 dark:border-gray-600 hover:bg-gray-100 dark:hover:bg-gray-700' : 'flex-1 bg-cyan-600 text-white hover:bg-cyan-700 flex items-center justify-center gap-2'}`}
                                >
                                    {!detectedPath && <FolderInput size={16} />}
                                    {t('settings.bridgeBrowse')}
                                </button>
                            </div>
                        </div>
                    )
                ) : (
                    <>
                        <div className="text-sm text-gray-600 dark:text-gray-300">
                            {t('settings.bridgeFound')
                                .replace('{total}', String(result.totalRemotes))
                                .replace('{supported}', String(result.servers.length))}
                        </div>
                        {result.servers.length > 0 && (
                            <div>
                                <div className="flex items-center justify-between mb-2">
                                    <span className="text-sm font-medium text-gray-700 dark:text-gray-300">{t('settings.bridgeSelectProfiles')}</span>
                                    <SelectShownButton
                                        selected={selectedIds}
                                        shownIds={importShownIds}
                                        filtering={importFilter.filtering}
                                        onChange={selectImport}
                                    />
                                </div>
                                <ServerChecklistSearch value={importFilter.query} onChange={importFilter.setQuery} />
                                <div className="border border-gray-200 dark:border-gray-600 rounded-lg max-h-[200px] overflow-y-auto">
                                    {importFilter.visible.length === 0 && importFilter.filtering && (
                                        <ServerChecklistNoMatch query={importFilter.query} />
                                    )}
                                    {importFilter.visible.map(s => {
                                        const dup = existingServerKeys.has(bridgeProfileKey({ ...s, protocol: s.protocol as ServerProfile['protocol'] }));
                                        return (
                                            <div key={s.id}
                                                className={`flex items-center gap-3 px-3 py-2 hover:bg-gray-50 dark:hover:bg-gray-700/50 cursor-pointer border-b border-gray-100 dark:border-gray-700 last:border-b-0 ${dup ? 'opacity-50' : ''}`}
                                                onClick={() => toggle(s.id, selectImport)}>
                                                <Checkbox checked={selectedIds.has(s.id)} disabled={committed} onChange={() => toggle(s.id, selectImport)} />
                                                <div className="min-w-0 flex-1">
                                                    <div className="text-sm font-medium truncate flex items-center gap-1.5">
                                                        {s.name}
                                                        {dup && <span className="text-[9px] px-1.5 py-0.5 rounded bg-amber-100 dark:bg-amber-900/30 text-amber-700 dark:text-amber-400 font-medium whitespace-nowrap">{t('settings.alreadyExists')}</span>}
                                                    </div>
                                                    <div className="text-xs text-gray-500 dark:text-gray-400 truncate">
                                                        {s.host}{s.port && s.port !== 443 ? `:${s.port}` : ''}{s.username ? ` - ${s.username}` : ''}
                                                    </div>
                                                </div>
                                                <div className="flex items-center gap-1.5 flex-shrink-0">
                                                    {s.hasStoredCredential && <Lock size={12} className="text-green-500" />}
                                                    <span className="text-[10px] text-gray-400 uppercase">{(s.protocol || 'ftp').toUpperCase()}</span>
                                                </div>
                                            </div>
                                        );
                                    })}
                                </div>
                                <div className="flex items-center justify-between gap-2 mt-1">
                                    <div className="flex-shrink-0">
                                        <ServerChecklistSummary
                                            selected={selectedIds}
                                            allIds={importAllIds}
                                            shownIds={importShownIds}
                                            filtering={importFilter.filtering}
                                        />
                                    </div>
                                    {(result.sourcePath || detectedPath) && (
                                        <span
                                            className="text-[11px] font-mono text-gray-400 dark:text-gray-500 truncate flex items-center gap-1 min-w-0"
                                            title={result.sourcePath || detectedPath || ''}
                                        >
                                            <FolderInput size={11} className="flex-shrink-0" />
                                            {/* dir=rtl left-truncates to keep the filename visible;
                                                the leading U+200E (LRM) stops bidi from relocating
                                                the path's leading slash to the trailing edge. */}
                                            <span className="truncate" dir="rtl">{'\u200e'}{result.sourcePath || detectedPath}</span>
                                        </span>
                                    )}
                                </div>
                            </div>
                        )}
                        {result.skipped.length > 0 && (
                            <div>
                                <div className="text-xs font-medium text-gray-500 dark:text-gray-400 mb-1">
                                    {t('settings.bridgeSkipped')} ({result.skipped.length})
                                </div>
                                <div className="text-xs text-gray-400 dark:text-gray-500 space-y-0.5 max-h-[110px] overflow-y-auto">
                                    {result.skipped.map((s, i) => (
                                        <div key={i} className="truncate">
                                            <span className="font-medium">{s.name}</span><span className="mx-1">-</span><span>{s.reason}</span>
                                        </div>
                                    ))}
                                </div>
                            </div>
                        )}
                        {result.warnings && result.warnings.length > 0 && (
                            <div>
                                <div className="text-xs font-medium text-amber-600 dark:text-amber-400 mb-1">
                                    {t('common.warning')} ({result.warnings.length})
                                </div>
                                <div className="text-xs text-gray-400 dark:text-gray-500 space-y-0.5 max-h-[110px] overflow-y-auto">
                                    {result.warnings.map((w, i) => (
                                        <div key={i} className="truncate">
                                            <span className="font-medium">{w.name}</span><span className="mx-1">-</span><span>{w.reason}</span>
                                        </div>
                                    ))}
                                </div>
                            </div>
                        )}
                        {selectedSecurityEntries.length > 0 && (
                            <ImportSecurityReview
                                entries={selectedSecurityEntries}
                                kept={keptRelaxed}
                                onToggle={id => setKeptRelaxed(prev => {
                                    const next = new Set(prev);
                                    if (next.has(id)) next.delete(id); else next.add(id);
                                    return next;
                                })}
                            />
                        )}
                    </>
                )}
                {alerts}
                <div className="flex gap-2">
                    {backBtn}
                    {result && result.servers.length > 0 && (
                        <button
                            onClick={confirmImport}
                            disabled={loading || committed || selectedIds.size === 0}
                            className="flex-1 px-4 py-2 text-sm bg-cyan-600 text-white rounded-lg hover:bg-cyan-700 disabled:opacity-50 flex items-center justify-center gap-2"
                        >
                            <Upload size={16} />
                            {t('settings.bridgeImportSelected').replace('{count}', String(selectedIds.size))}
                        </button>
                    )}
                </div>
            </div>
        );
    }

    // ---- Export view ----
    const unsupportedCount = servers.length - exportable.length;
    return (
        <div className="space-y-4">
            {secretNote()}
            <div className="text-sm text-gray-600 dark:text-gray-300">
                {t('settings.bridgeExportNotice').replace('{app}', app)}
            </div>
            <div>
                <div className="flex items-center justify-between mb-2">
                    <span className="text-sm font-medium text-gray-700 dark:text-gray-300">{t('settings.selectServersToExport')}</span>
                    <SelectShownButton
                        selected={exportSelectedIds}
                        shownIds={exportShownIds}
                        filtering={exportFilter.filtering}
                        onChange={setExportSelectedIds}
                    />
                </div>
                <ServerChecklistSearch value={exportFilter.query} onChange={exportFilter.setQuery} />
                <div className="border border-gray-200 dark:border-gray-600 rounded-lg max-h-[220px] overflow-y-auto">
                    {exportFilter.visible.length === 0 && exportFilter.filtering && (
                        <ServerChecklistNoMatch query={exportFilter.query} />
                    )}
                    {exportFilter.visible.map(s => {
                        const ok = supported.includes(s.protocol || 'ftp');
                        const refusal = meta?.exportRefusals?.[s.protocol || 'ftp'];
                        const unsupportedText = refusal
                            ?? t('settings.bridgeUnsupportedProto').replace('{protocol}', (s.protocol || 'ftp').toUpperCase()).replace('{app}', app);
                        return (
                            <div key={s.id}
                                className={`flex items-center gap-3 px-3 py-2 border-b border-gray-100 dark:border-gray-700 last:border-b-0 ${ok ? 'hover:bg-gray-50 dark:hover:bg-gray-700/50 cursor-pointer' : 'opacity-50'}`}
                                onClick={() => ok && toggle(s.id, setExportSelectedIds)}>
                                <Checkbox checked={ok && exportSelectedIds.has(s.id)} disabled={!ok} onChange={() => ok && toggle(s.id, setExportSelectedIds)} />
                                <div className="w-2 h-2 rounded-full flex-shrink-0" style={{ backgroundColor: s.color || '#6B7280' }} />
                                <div className="min-w-0 flex-1">
                                    <div className="text-sm font-medium truncate">{s.name}</div>
                                    <div className="text-xs text-gray-500 dark:text-gray-400 truncate" title={ok ? undefined : unsupportedText}>
                                        {ok ? `${s.host}:${s.port} - ${shownUsername(s)}` : unsupportedText}
                                    </div>
                                </div>
                                <span className="text-[10px] text-gray-400 uppercase flex-shrink-0">{s.protocol || 'ftp'}</span>
                            </div>
                        );
                    })}
                </div>
                <ServerChecklistSummary
                    selected={exportSelectedIds}
                    allIds={exportableIds}
                    shownIds={exportShownIds}
                    shownRows={exportFilter.visible.length}
                    filtering={exportFilter.filtering}
                >
                    {unsupportedCount > 0 && ` (${t('settings.bridgeSkippedCount', { count: unsupportedCount })})`}
                </ServerChecklistSummary>
            </div>
            {meta?.secretPolicy !== 'metadata' && (
                <div className="flex items-center gap-3 p-3 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-800 rounded-lg">
                    <Checkbox
                        checked={includeCredentials}
                        onChange={setIncludeCredentials}
                        label={
                            <div>
                                <div className="text-sm font-medium flex items-center gap-1"><Lock size={14} />{t('settings.includeCredentials')}</div>
                                <div className="text-xs text-gray-500 dark:text-gray-400">{t('settings.includeCredentialsHint')}</div>
                            </div>
                        }
                    />
                </div>
            )}
            {exportResult && exportResult.skipped.length > 0 && (
                <div>
                    <div className="text-xs font-medium text-gray-500 dark:text-gray-400 mb-1">
                        {t('settings.bridgeSkipped')} ({exportResult.skipped.length})
                    </div>
                    <div className="text-xs text-gray-400 dark:text-gray-500 space-y-0.5 max-h-[110px] overflow-y-auto">
                        {exportResult.skipped.map((s, i) => (
                            <div key={i} className="truncate" title={s.reason}>
                                <span className="font-medium">{s.name}</span><span className="mx-1">-</span><span>{s.reason}</span>
                            </div>
                        ))}
                    </div>
                </div>
            )}
            {exportResult && exportResult.warnings.length > 0 && (
                <div>
                    <div className="text-xs font-medium text-amber-600 dark:text-amber-400 mb-1">
                        {t('common.warning')} ({exportResult.warnings.length})
                    </div>
                    <div className="text-xs text-gray-400 dark:text-gray-500 space-y-0.5 max-h-[110px] overflow-y-auto">
                        {exportResult.warnings.map((warning, i) => (
                            <div key={i} className="break-words" title={warning.reason}>
                                <span className="font-medium">{warning.name}</span><span className="mx-1">-</span><span>{warning.reason}</span>
                            </div>
                        ))}
                    </div>
                </div>
            )}
            {exportable.length === 0 && (
                <div className="text-sm text-amber-600 dark:text-amber-400 flex items-center gap-2">
                    <AlertCircle size={14} />{t('settings.bridgeNoExportable').replace('{app}', app)}
                </div>
            )}
            {alerts}
            <div className="flex gap-2">
                {backBtn}
                <button
                    onClick={runExport}
                    disabled={loading || exportSelectedIds.size === 0}
                    className="flex-1 px-4 py-2 text-sm bg-cyan-600 text-white rounded-lg hover:bg-cyan-700 disabled:opacity-50 flex items-center justify-center gap-2"
                >
                    {loading ? <span className="animate-spin w-4 h-4 border-2 border-white border-t-transparent rounded-full" /> : <Download size={16} />}
                    {t('settings.bridgeExportButton').replace('{count}', String(exportSelectedIds.size))}
                </button>
            </div>
        </div>
    );
};
