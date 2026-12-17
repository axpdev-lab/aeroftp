// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * useAutoUpdate Hook
 * Extracted from App.tsx during modularization (v1.3.1)
 *
 * Checks for app updates on startup (5s delay) and provides manual check.
 * Uses invoke('check_update') backend command and sends OS notifications.
 *
 * When a newer version exists but the asset for the installed format (e.g. .deb)
 * is not yet available (CI still building), retries every 30 minutes instead of 24h.
 *
 * Props: activityLog (for logging update check results)
 * Returns: updateAvailable (UpdateInfo | null), setUpdateAvailable, checkForUpdate
 */

import { useState, useCallback, useEffect, useRef, useLayoutEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { sendNotification } from '@tauri-apps/plugin-notification';
import type { OperationType, OperationStatus } from './useActivityLog';
import { isNewerRelease } from '../utils/releaseVersion';

export interface UpdateInfo {
  has_update: boolean;
  latest_version?: string;
  download_url?: string;
  current_version: string;
  install_format: string;
}

interface UseAutoUpdateProps {
  activityLog: {
    log: (operation: OperationType, message: string, status?: OperationStatus, details?: string) => string;
  };
  /**
   * When true, skips the startup check and the periodic 24h interval.
   * Manual `checkForUpdate(true)` invocations are unaffected so the user can
   * still trigger a check on demand from Settings. Used by users who manage
   * updates externally (WinGet, AUR, Snap auto-refresh): see issue #123.
   */
  disabled?: boolean;
}

const THIRTY_MINUTES = 30 * 60 * 1000;
const TWENTY_FOUR_HOURS = 24 * 60 * 60 * 1000;
const RETRYABLE_UPDATE_FORMATS = new Set(['deb', 'rpm', 'appimage', 'msi', 'exe', 'portable', 'dmg']);

export const useAutoUpdate = ({ activityLog, disabled = false }: UseAutoUpdateProps) => {
  const [updateAvailable, setUpdateAvailable] = useState<UpdateInfo | null>(null);
  const pendingRetryRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Ref to always access latest activityLog without re-creating callbacks
  const activityLogRef = useRef(activityLog);
  useLayoutEffect(() => { activityLogRef.current = activityLog; }, [activityLog]);

  const sendSystemNotification = useCallback(async (title: string, body: string) => {
    try {
      await sendNotification({ title, body });
    } catch (error) {
      console.warn('System notification unavailable:', error);
    }
  }, []);

  const checkForUpdate = useCallback(async (manual = false) => {
    try {
      const info: UpdateInfo = await invoke('check_update');

      if (info.has_update && info.install_format === 'snap') {
        if (manual) {
          await sendSystemNotification(
            'Updates managed by Snap Store',
            'Run: sudo snap refresh aeroftp'
          );
          activityLogRef.current.log('INFO',
            `[Manual] v${info.latest_version} available. Updates managed by Snap Store. Run: sudo snap refresh aeroftp`,
            'success'
          );
        }
        return; // Early return prevents setting updateAvailable which shows the banner
      }

      // Microsoft Store (MSIX) installs are updated by the Store. The backend
      // never offers a download for them, so only report the state on a manual check.
      if (info.install_format === 'msix') {
        if (manual) {
          const newer = isNewerRelease(info.latest_version, info.current_version);
          const body = newer
            ? `Version ${info.latest_version} is out. The Microsoft Store installs it automatically, or open the Store to update now.`
            : `You're running the latest version (${info.current_version})`;
          await sendSystemNotification(newer ? 'Updates managed by Microsoft Store' : 'No Update Available', body);
          activityLogRef.current.log('INFO', `[Manual] ${body}`, newer ? 'pending' : 'success');
        }
        return;
      }

      setUpdateAvailable(info);

      if (info.has_update) {
        await sendSystemNotification(
          'AeroFTP Update Available!',
          `Version ${info.latest_version} is ready.`
        );
        const checkType = manual ? '[Manual]' : '[Auto]';
        activityLogRef.current.log('INFO', `${checkType} Update v${info.latest_version} available! (current: v${info.current_version}, format: ${info.install_format?.toUpperCase() || 'DEB'})`, 'success');
        await invoke('log_update_detection', { version: info.latest_version || '' });

        // Asset found: clear any pending retry
        if (pendingRetryRef.current) {
          clearTimeout(pendingRetryRef.current);
          pendingRetryRef.current = null;
        }
      } else {
        // Newer version exists but asset not yet available: retry in 30 minutes
        const assetPending =
          !!info.latest_version &&
          info.latest_version !== info.current_version &&
          RETRYABLE_UPDATE_FORMATS.has((info.install_format || '').toLowerCase());
        if (assetPending) {
          activityLogRef.current.log('INFO', `[Auto] v${info.latest_version} released but .${info.install_format || 'deb'} not yet available, retrying in 30min`, 'pending');
          if (pendingRetryRef.current) clearTimeout(pendingRetryRef.current);
          pendingRetryRef.current = setTimeout(() => {
            pendingRetryRef.current = null;
            checkForUpdate(false);
          }, THIRTY_MINUTES);
        } else if (manual && info.latest_version && info.latest_version !== info.current_version) {
          await sendSystemNotification(
            'Update Available',
            `Version ${info.latest_version} exists, but no signed package is available for ${info.install_format?.toUpperCase() || 'this'} installs.`
          );
          activityLogRef.current.log('INFO', `[Manual] v${info.latest_version} exists but no signed .${info.install_format || 'package'} asset is available for this install path`, 'pending');
        } else if (manual) {
          await sendSystemNotification('No Update Available', `You're running the latest version (${info.current_version})`);
          activityLogRef.current.log('INFO', `[Manual] Up to date: v${info.current_version} (${info.install_format?.toUpperCase() || 'DEB'})`, 'success');
        }
      }
    } catch (error) {
      console.error('Update check failed:', error);
      if (manual) {
        activityLogRef.current.log('ERROR', `Update check failed: ${error}`, 'error');
      }
    }
  }, [sendSystemNotification]);

  // Check on startup (5s delay) + periodic every 24h.
  // When the user has opted out (manages updates via WinGet/AUR/Snap), skip
  // both: manual checkForUpdate() calls are still honored.
  useEffect(() => {
    if (disabled) {
      if (pendingRetryRef.current) {
        clearTimeout(pendingRetryRef.current);
        pendingRetryRef.current = null;
      }
      return;
    }

    const timer = setTimeout(() => {
      checkForUpdate(false);
    }, 5000);

    const interval = setInterval(() => {
      checkForUpdate(false);
    }, TWENTY_FOUR_HOURS);

    return () => {
      clearTimeout(timer);
      clearInterval(interval);
      if (pendingRetryRef.current) clearTimeout(pendingRetryRef.current);
    };
  }, [checkForUpdate, disabled]);

  return {
    updateAvailable,
    setUpdateAvailable,
    checkForUpdate,
  };
};

export default useAutoUpdate;
