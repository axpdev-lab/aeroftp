// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * FileAssociationsPanel
 *
 * Compact OS-backed File associations section for Settings > File Handling.
 * - Shows current default status for AeroFTP-owned formats and common archives.
 * - Linux: direct xdg-mime apply (immediate).
 * - Windows: opens Default apps; never writes protected UserChoice.
 * - macOS: best-effort (no live Mac validation on this host).
 *
 * A separate Protocol links (URL handlers) section below the file types covers
 * the OS protocol-handler catalog (src-tauri/installer/url-schemes.json) on
 * every platform, macOS included: `url_handlers_status` / `url_handlers_apply`.
 *
 * Defaults come from the OS; Windows registration choices come from the installer.
 */

import React, { useCallback, useEffect, useId, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { RefreshCw, CheckCircle2, AlertCircle, ExternalLink, Archive, FileCheck, Link2 } from 'lucide-react';
import { useTranslation } from '../../i18n';

interface FileAssociationItem {
  key: string;
  label: string;
  extensions: string[];
  isDefault: boolean;
  isAvailable: boolean;
  currentHandler?: string | null;
  action: string; // 'direct' | 'os_confirmation' | 'best_effort' | 'unsupported'
}

interface WindowsIntegration {
  ownedFormats: boolean;
  archiveFormats: boolean;
  managedBy: 'nsis' | 'msi' | 'portable' | 'msix';
  canChange: boolean;
}

interface FileAssociationStatus {
  platform: string;
  canApplyDirectly: boolean;
  requiresOsConfirmation: boolean;
  items: FileAssociationItem[];
  windowsIntegration?: WindowsIntegration | null;
  windowsIntegrationError?: string | null;
}

interface ApplyResult {
  applied: string[];
  requiresConfirmation: string[];
  platformNote?: string | null;
  error?: string | null;
}

/** One row of the OS protocol-handler catalog (the schemes in
 *  src-tauri/installer/url-schemes.json), as `url_handlers_status` and
 *  `url_handlers_apply` report it. */
interface UrlHandlerStatus {
  scheme: string;
  enabled: boolean;
  currentHandler: string | null;
  isDefault: boolean;
  managedBy: string;
  canMakeDefault: boolean;
}

interface FileAssociationsPanelProps {
  compact?: boolean;
}

export const FileAssociationsPanel: React.FC<FileAssociationsPanelProps> = ({ compact = true }) => {
  const t = useTranslation();
  const [status, setStatus] = useState<FileAssociationStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [applyingKey, setApplyingKey] = useState<string | null>(null);
  const [savingIntegration, setSavingIntegration] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  // Protocol links (URL handlers): a separate OS catalog from file
  // associations, shown on every platform, macOS included.
  const [urlHandlers, setUrlHandlers] = useState<UrlHandlerStatus[] | null>(null);
  // Two error slots: a failed status read, owned by the reads, and a failed
  // apply, owned by the applies. A read never clears the apply failure.
  const [urlHandlersStatusError, setUrlHandlersStatusError] = useState<string | null>(null);
  const [urlHandlersApplyError, setUrlHandlersApplyError] = useState<string | null>(null);
  const [applyingUrlScheme, setApplyingUrlScheme] = useState<string | null>(null);
  // Sequence of the URL handler catalog: every status read takes the next
  // number, and an apply advances it when it starts and again when it
  // settles. A read lands (result and error alike) only while it still holds
  // the latest number, so neither an older read nor a read that began before
  // an apply ever overwrites a newer state.
  const urlHandlersSeq = useRef(0);
  // True from the start of an apply until its failure is reported, the
  // recovery read included: a Refresh started meanwhile does not clear it.
  const urlHandlerApplyPending = useRef(false);
  // True from an apply failure until a status read lands as the latest one:
  // the rows shown until then may not be the OS state (the recovery read, or
  // a Refresh that superseded it, is still running), so no row is actionable.
  const [urlHandlersAwaitingRead, setUrlHandlersAwaitingRead] = useState(false);
  const urlHandlerIdBase = useId();

  const loadStatus = useCallback(async (isRefresh = false) => {
    if (isRefresh) setRefreshing(true);
    setError(null);
    try {
      const s = await invoke<FileAssociationStatus>('file_associations_status');
      setStatus(s);
    } catch (e: any) {
      setError(String(e?.message || e || t('settings.fileAssociationStatusFailed') || 'Failed to load association status'));
    } finally {
      if (isRefresh) setRefreshing(false);
      setLoading(false);
    }
  }, [t]);

  const loadUrlHandlers = useCallback(async () => {
    const seq = ++urlHandlersSeq.current;
    try {
      const list = await invoke<UrlHandlerStatus[]>('url_handlers_status');
      if (seq !== urlHandlersSeq.current) return;
      setUrlHandlers(Array.isArray(list) ? list : []);
      setUrlHandlersStatusError(null);
      setUrlHandlersAwaitingRead(false);
    } catch (e: any) {
      if (seq !== urlHandlersSeq.current) return;
      setUrlHandlers([]);
      setUrlHandlersStatusError(String(e?.message || e || 'Failed to load protocol link status'));
      setUrlHandlersAwaitingRead(false);
    }
  }, []);

  useEffect(() => {
    loadStatus(false);
    void loadUrlHandlers();
  }, [loadStatus, loadUrlHandlers]);

  const refresh = useCallback(() => {
    // An explicit Refresh after an apply settled retires its failure; one
    // started while the apply or its recovery runs leaves it to be reported.
    if (!urlHandlerApplyPending.current) setUrlHandlersApplyError(null);
    void loadStatus(true);
    void loadUrlHandlers();
  }, [loadStatus, loadUrlHandlers]);

  // Toggle "accept links" and "make default" are separate actions:
  // `enabled` accepts links in the app, `makeDefault` asks the OS to hand
  // the scheme to AeroFTP. Both return the whole catalog, applied here.
  const applyUrlHandler = useCallback(async (scheme: string, enabled: boolean, makeDefault: boolean) => {
    urlHandlersSeq.current += 1;
    urlHandlerApplyPending.current = true;
    setApplyingUrlScheme(`${scheme}:${makeDefault ? 'default' : 'toggle'}`);
    setUrlHandlersApplyError(null);
    try {
      const list = await invoke<UrlHandlerStatus[]>('url_handlers_apply', { scheme, enabled, makeDefault });
      // Any status read still in flight began before this result.
      urlHandlersSeq.current += 1;
      setUrlHandlers(Array.isArray(list) ? list : []);
      setUrlHandlersStatusError(null);
      setUrlHandlersAwaitingRead(false);
    } catch (e: any) {
      urlHandlersSeq.current += 1;
      setUrlHandlersAwaitingRead(true);
      // Show the real OS state with the failure: the recovery read has its
      // own slot, so it never clears the failure reported here.
      await loadUrlHandlers();
      setUrlHandlersApplyError(String(e?.message || e || 'Failed to apply protocol link setting'));
    } finally {
      urlHandlerApplyPending.current = false;
      setApplyingUrlScheme(null);
    }
  }, [loadUrlHandlers]);

  const makeDefault = useCallback(async (key: string) => {
    setApplyingKey(key);
    setError(null);
    setNote(null);
    try {
      const res = await invoke<ApplyResult>('file_associations_set_default', { keys: [key] });
      if (res.platformNote) setNote(res.platformNote);
      if (res.error) setError(res.error);
      // Always refresh to reflect real OS state (especially on Win after user returns)
      await loadStatus(true);
    } catch (e: any) {
      setError(String(e?.message || e || t('settings.fileAssociationApplyFailed') || 'Failed to apply association'));
    } finally {
      setApplyingKey(null);
    }
  }, [loadStatus, t]);

  const openOsSettings = useCallback(async () => {
    setError(null);
    try {
      await invoke('file_associations_open_settings');
      setNote(t('settings.fileAssociationWindowsConfirm') || 'Windows Default apps opened. Choose AeroFTP for the desired extensions, then return and Refresh.');
    } catch (e: any) {
      setError(String(e?.message || e || 'Failed to open OS settings'));
    }
  }, [t]);

  const updateIntegration = useCallback(async (field: 'ownedFormats' | 'archiveFormats', enabled: boolean) => {
    const current = status?.windowsIntegration;
    if (!current?.canChange || savingIntegration) return;
    setSavingIntegration(true);
    setError(null);
    setNote(null);
    try {
      const next = { ...current, [field]: enabled };
      const applied = await invoke<WindowsIntegration>('file_associations_set_integration', {
        ownedFormats: next.ownedFormats,
        archiveFormats: next.archiveFormats,
      });
      setStatus(previous => previous ? { ...previous, windowsIntegration: applied } : previous);
      await loadStatus(true);
    } catch (e: unknown) {
      // Refresh any partially applied OS state before displaying the failure.
      await loadStatus(true);
      setError(String(e instanceof Error ? e.message : e));
    } finally {
      setSavingIntegration(false);
    }
  }, [status?.windowsIntegration, savingIntegration, loadStatus]);

  if (loading && !status) {
    return (
      <div className="text-sm text-gray-500 py-2">{t('settings.loading')}</div>
    );
  }

  const platform = status?.platform || 'unknown';
  const isLinux = platform === 'linux';
  const isWindows = platform === 'windows';
  const isMac = platform === 'macos';

  const aeroKeys = ['aerovault', 'aerozip', 'profile', 'keystore', 'script'];
  const archiveKeys = ['zip', 'sevenz', 'rar', 'tar', 'single_stream'];

  const aeroItems = (status?.items || []).filter(i => aeroKeys.includes(i.key));
  const archiveItems = (status?.items || []).filter(i => archiveKeys.includes(i.key));

  const renderRow = (item: FileAssociationItem) => {
    const isDef = item.isDefault;
    const extChips = item.extensions.slice(0, 4).map((ext, idx) => (
      <span key={idx} className="inline-block px-1.5 py-0.5 text-[10px] rounded bg-gray-100 dark:bg-gray-700 text-gray-600 dark:text-gray-300 mr-1 font-mono">
        {ext}
      </span>
    ));
    const more = item.extensions.length > 4 ? <span className="text-[10px] text-gray-400">+{item.extensions.length - 4}</span> : null;

    // Status column. Default rows say it once, in the action column, so this stays
    // empty for them (avoids the duplicated "Default / Default" pair).
    let stateLabel: React.ReactNode = null;
    if (!isDef) {
      if (item.isAvailable) {
        stateLabel = (
          <span className="text-xs text-gray-500 dark:text-gray-400">{t('settings.fileAssociationAvailable') || 'Available'}</span>
        );
      } else if (item.currentHandler) {
        stateLabel = (
          <span className="text-xs text-amber-600 dark:text-amber-400">{t('settings.fileAssociationOther') || 'Handled by another app'}</span>
        );
      } else {
        stateLabel = (
          <span className="text-xs text-gray-400">{t('settings.fileAssociationUnknown') || 'Unknown'}</span>
        );
      }
    }

    const actionEl = (() => {
      if (isDef) {
        return (
          <span className="text-xs text-emerald-600 dark:text-emerald-400 flex items-center gap-1">
            <CheckCircle2 size={14} /> {t('settings.fileAssociationDefault') || 'Default'}
          </span>
        );
      }
      if (item.action === 'unsupported') {
        return <span className="text-xs text-gray-400">-</span>;
      }
      const busy = applyingKey === item.key;
      const disabled = busy || savingIntegration;
      if (isLinux && item.action === 'direct') {
        return (
          <button
            onClick={() => makeDefault(item.key)}
            disabled={disabled}
            className="text-xs px-2 py-1 rounded border border-gray-300 dark:border-gray-600 hover:bg-gray-50 dark:hover:bg-gray-800 disabled:opacity-60"
          >
            {busy ? '…' : (t('settings.fileAssociationMakeDefault') || 'Make default')}
          </button>
        );
      }
      // Windows + mac best-effort: clicking opens OS UI
      return (
        <button
          onClick={() => makeDefault(item.key)}
          disabled={disabled}
          className="text-xs px-2 py-1 rounded border border-gray-300 dark:border-gray-600 hover:bg-gray-50 dark:hover:bg-gray-800 disabled:opacity-60 flex items-center gap-1"
          title={isWindows ? t('settings.fileAssociationWindowsConfirm') : undefined}
        >
          {busy ? '…' : (t('settings.fileAssociationOpenSettings') || 'Open settings')}
          {isWindows && <ExternalLink size={11} />}
        </button>
      );
    })();

    return (
      <div key={item.key} className="flex items-center justify-between gap-3 px-3 py-2 border-b border-gray-100 dark:border-gray-800 last:border-b-0 text-sm">
        <div className="min-w-0 flex-1">
          <div className="font-medium text-gray-800 dark:text-gray-100 flex items-center gap-2">
            {item.key.includes('zip') || item.key.includes('tar') || item.key === 'rar' || item.key === 'sevenz' || item.key === 'single_stream' ? (
              <Archive size={14} className="text-gray-400 shrink-0" />
            ) : (
              <FileCheck size={14} className="text-gray-400 shrink-0" />
            )}
            <span>{item.label}</span>
          </div>
          <div className="mt-0.5 flex items-center gap-1 flex-wrap">
            {extChips}{more}
          </div>
          {item.currentHandler && !isDef && (
            <div className="text-[10px] text-gray-400 mt-0.5 truncate" title={item.currentHandler}>
              {t('settings.fileAssociationCurrentHandler') || 'Current'}: {item.currentHandler}
            </div>
          )}
        </div>

        <div className="flex items-center gap-3 shrink-0">
          <div className="text-right min-w-[80px]">{stateLabel}</div>
          <div className="min-w-[104px] flex justify-end">{actionEl}</div>
        </div>
      </div>
    );
  };

  const renderUrlHandlerRow = (row: UrlHandlerStatus) => {
    // Disable every URL action while one apply is pending, so two
    // url_handlers_apply calls cannot race each other, and after a failed
    // apply until the read that wins (recovery or a later Refresh) lands.
    const busy = applyingUrlScheme !== null || urlHandlersAwaitingRead;
    // The backend refuses to make a scheme default while AeroFTP does not
    // accept its links, so the action waits for Accept links.
    const showMakeDefault = row.canMakeDefault && !row.isDefault;
    const needsEnabled = showMakeDefault && !row.enabled;
    // Accessible names carry the row's scheme (the visible text stays the
    // same), so each row's controls are distinct for assistive technology.
    const schemeId = `${urlHandlerIdBase}url-handler-scheme-${row.scheme}`;
    const enabledLabelId = `${urlHandlerIdBase}url-handler-enabled-${row.scheme}`;
    const makeDefaultId = `${urlHandlerIdBase}url-handler-make-default-${row.scheme}`;
    const enableFirstId = `${urlHandlerIdBase}url-handler-enable-first-${row.scheme}`;
    return (
      <div key={row.scheme} data-url-handler-row className="flex items-center justify-between gap-3 px-3 py-2 border-b border-gray-100 dark:border-gray-800 last:border-b-0 text-sm">
        <div className="min-w-0 flex-1">
          <div className="font-medium text-gray-800 dark:text-gray-100 flex items-center gap-2">
            <Link2 size={14} className="text-gray-400 shrink-0" />
            <span id={schemeId} className="font-mono">{row.scheme}://</span>
            {row.isDefault && (
              <span className="text-xs text-emerald-600 dark:text-emerald-400 flex items-center gap-1">
                <CheckCircle2 size={14} /> {t('settings.fileAssociationDefault') || 'Default'}
              </span>
            )}
          </div>
          {row.currentHandler && (
            <div className="text-[10px] text-gray-400 mt-0.5 truncate" title={row.currentHandler}>
              {t('settings.fileAssociationCurrentHandler') || 'Current handler'}: {row.currentHandler}
            </div>
          )}
          {needsEnabled && (
            <div id={enableFirstId} className="text-[10px] text-gray-500 dark:text-gray-400 mt-0.5">
              {t('urlHandlers.enableFirst')}
            </div>
          )}
        </div>
        <div className="flex items-center gap-3 shrink-0">
          <label className="flex items-center gap-1.5 text-xs text-gray-700 dark:text-gray-200">
            <input
              type="checkbox"
              checked={row.enabled}
              disabled={busy}
              aria-labelledby={`${enabledLabelId} ${schemeId}`}
              onChange={event => void applyUrlHandler(row.scheme, event.target.checked, false)}
            />
            <span id={enabledLabelId}>{t('urlHandlers.enabled')}</span>
          </label>
          {showMakeDefault && (
            <button
              id={makeDefaultId}
              onClick={() => { if (row.enabled) void applyUrlHandler(row.scheme, true, true); }}
              disabled={busy || needsEnabled}
              aria-labelledby={`${makeDefaultId} ${schemeId}`}
              aria-describedby={needsEnabled ? enableFirstId : undefined}
              title={needsEnabled ? t('urlHandlers.enableFirst') : undefined}
              className="text-xs px-2 py-1 rounded border border-gray-300 dark:border-gray-600 hover:bg-gray-50 dark:hover:bg-gray-800 disabled:opacity-60 disabled:cursor-not-allowed"
            >
              {t('urlHandlers.makeDefault')}
            </button>
          )}
        </div>
      </div>
    );
  };

  const displayedError = error || status?.windowsIntegrationError;

  return (
    <div className={compact ? 'space-y-3' : 'space-y-4'}>
      <div className="flex items-center justify-between">
        <div>
          <div className="text-sm font-semibold text-gray-700 dark:text-gray-200">{t('settings.fileAssociations') || 'File associations'}</div>
          <p className="text-xs text-gray-500 dark:text-gray-400 mt-0.5">
            {t('settings.fileAssociationsDesc') || 'Control which file types open with AeroFTP by default.'}
          </p>
        </div>
        <div className="flex items-center gap-2">
          {isWindows && (
            <button
              onClick={openOsSettings}
              className="text-xs px-2 py-1 rounded border border-gray-300 dark:border-gray-600 hover:bg-gray-50 dark:hover:bg-gray-800 flex items-center gap-1"
            >
              {t('settings.fileAssociationOpenSettings') || 'Open settings'} <ExternalLink size={12} />
            </button>
          )}
          <button
            onClick={refresh}
            disabled={refreshing || savingIntegration}
            className="p-1.5 rounded hover:bg-gray-100 dark:hover:bg-gray-800 text-gray-500"
            title={t('settings.fileAssociationRefresh') || 'Refresh'}
            aria-label={t('settings.fileAssociationRefresh') || 'Refresh'}
          >
            <RefreshCw size={15} className={refreshing ? 'animate-spin' : ''} />
          </button>
        </div>
      </div>

      {displayedError && (
        <div className="flex items-start gap-2 text-xs text-red-600 dark:text-red-400 bg-red-50 dark:bg-red-950/30 p-2 rounded">
          <AlertCircle size={14} className="mt-0.5" />
          <span>{displayedError}</span>
        </div>
      )}
      {note && !displayedError && (
        <div className="text-xs text-amber-600 dark:text-amber-400 bg-amber-50 dark:bg-amber-950/20 p-2 rounded">
          {note}
        </div>
      )}

      {isWindows && status?.windowsIntegration && (
        <fieldset disabled={savingIntegration || refreshing || applyingKey !== null || !status.windowsIntegration.canChange}
          className="space-y-2 rounded-lg border border-gray-200 dark:border-gray-700 p-3">
          <legend className="px-1 text-sm font-semibold text-gray-700 dark:text-gray-200">{t('settings.fileAssociationIntegrationTitle')}</legend>
          <label className="flex items-center gap-2 text-sm text-gray-700 dark:text-gray-200">
            <input type="checkbox" checked={status.windowsIntegration.ownedFormats}
              onChange={event => void updateIntegration('ownedFormats', event.target.checked)} />
            {t('settings.fileAssociationRegisterOwned')}
          </label>
          <label className="flex items-center gap-2 text-sm text-gray-700 dark:text-gray-200">
            <input type="checkbox" checked={status.windowsIntegration.archiveFormats}
              onChange={event => void updateIntegration('archiveFormats', event.target.checked)} />
            {t('settings.fileAssociationRegisterArchives')}
          </label>
          <p className="text-xs text-gray-500 dark:text-gray-400">{t('settings.fileAssociationIntegrationDesc')}</p>
          {!status.windowsIntegration.canChange && status.windowsIntegration.managedBy !== 'msix' && <p className="text-xs text-gray-500 dark:text-gray-400">{t('settings.fileAssociationIntegrationPortable')}</p>}
          {status.windowsIntegration.managedBy === 'msix' && <p className="text-xs text-gray-500 dark:text-gray-400">{t('settings.fileAssociationIntegrationStore')}</p>}
          {status.windowsIntegration.managedBy === 'msi' && <p className="text-xs text-gray-500 dark:text-gray-400">{t('settings.fileAssociationIntegrationAdmin')}</p>}
        </fieldset>
      )}

      {/* AeroFTP formats */}
      <div>
        <div className="text-xs uppercase tracking-wide text-gray-500 dark:text-gray-400 mb-1">
          {t('settings.fileAssociationsAeroFormats') || 'AeroFTP formats'}
        </div>
        <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden bg-white dark:bg-gray-900">
          {aeroItems.length > 0 ? aeroItems.map(renderRow) : (
            <div className="p-2 text-xs text-gray-400">-</div>
          )}
        </div>
      </div>

      {/* Compressed archives */}
      <div>
        <div className="text-xs uppercase tracking-wide text-gray-500 dark:text-gray-400 mb-1">
          {t('settings.fileAssociationsArchives') || 'Compressed archives'}
        </div>
        <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden bg-white dark:bg-gray-900">
          {archiveItems.length > 0 ? archiveItems.map(renderRow) : (
            <div className="p-2 text-xs text-gray-400">-</div>
          )}
        </div>
      </div>

      {/* Protocol links (URL handlers): every platform, macOS included; a
          separate catalog from the file associations above. */}
      <div>
        <div className="text-xs uppercase tracking-wide text-gray-500 dark:text-gray-400 mb-1">
          {t('urlHandlers.title')}
        </div>
        <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden bg-white dark:bg-gray-900">
          {[urlHandlersApplyError, urlHandlersStatusError].map((message, index) => message && (
            <div key={index} data-url-handlers-error={index === 0 ? 'apply' : 'status'} className="flex items-start gap-2 text-xs text-red-600 dark:text-red-400 bg-red-50 dark:bg-red-950/30 p-2 m-2 rounded">
              <AlertCircle size={14} className="mt-0.5 shrink-0" />
              <span>{message}</span>
            </div>
          ))}
          {urlHandlers === null ? (
            <div className="p-2 text-xs text-gray-400">{t('settings.loading')}</div>
          ) : urlHandlers.length > 0 ? urlHandlers.map(renderUrlHandlerRow) : (
            !urlHandlersStatusError && !urlHandlersApplyError && <div className="p-2 text-xs text-gray-400">-</div>
          )}
        </div>
      </div>

      <div className="text-[10px] text-gray-400 dark:text-gray-500 pt-1">
        {isLinux && t('settings.fileAssociationLinuxApplied')}
        {isWindows && t('settings.fileAssociationWindowsConfirm')}
        {isMac && t('settings.fileAssociationMacBestEffort')}
        {!isLinux && !isWindows && !isMac && t('settings.fileAssociationUnknown')}
      </div>
    </div>
  );
};
