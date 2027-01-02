// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * useCloudSync Hook
 * Extracted from App.tsx during modularization (v1.4.1)
 *
 * Manages AeroCloud state, event listeners, and tray menu actions:
 *   - Cloud config initialization on mount
 *   - cloud-sync-status event listener (active/idle/syncing/error/disabled)
 *   - cloud_sync_complete event listener
 *   - menu-event listener for tray actions (sync_now, pause, open_folder, check_update)
 */

import { useState, useCallback, useEffect, useRef, useLayoutEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { createTauriListener } from './useTauriListener';
import { refusedCleartextHost } from '../utils/cleartextConsent';
import { logger } from '../utils/logger';
import { selectAeroCloudProfile } from '../utils/liveConnection';
import { loadSavedServerProfiles } from '../utils/serverProfileStore';
import {
  createRecoveryNoticeAckDriver,
  createRecoveryNoticeSession,
  type RecoveryBackupNotice,
} from './cloudRecoveryNotices';
import type { ActivityLogContextValue } from './useActivityLog';
import type { useHumanizedLog } from './useHumanizedLog';

interface UseCloudSyncOptions {
  activityLog: ActivityLogContextValue;
  humanLog: ReturnType<typeof useHumanizedLog>;
  t: (key: string, params?: Record<string, string | number>) => string;
  checkForUpdate: (manual?: boolean) => void;
  isAppLocked: boolean;
  /** The vault or the account is locked: nobody sees the Activity Log. */
  windowLocked: boolean;
  /** The account in the window; `undefined` until it is known. */
  account: number | null | undefined;
  /** The file panels a cycle refreshes when it ends: the remote one only
   *  while a server is open, as a cycle needs none. */
  filePanels?: { isConnected: boolean; refreshRemote: () => void; refreshLocal: () => void };
}

/**
 * Saves AeroCloud settings edited from `readAs`, the configuration the
 * settings view read, and resolves to the configuration saved. The backend
 * merges the draft over the file as it is then: what the file gained since
 * `readAs` and the user did not edit (a folder a sync placed, the last sync
 * time, the pause) is kept, and a save from a setup replaced meanwhile is
 * refused. Every settings view saves through here.
 */
export async function saveCloudSettings<T extends object>(config: T, readAs: T): Promise<T | null> {
  const saved = await invoke<T | null>('save_cloud_config_cmd', { config, readAs });
  // A save emits no status event: the app's AeroCloud identity reads the
  // file again, and drops any read that started before the save.
  for (const reread of configRereads) reread();
  return saved;
}

/** The config reads of every mounted `useCloudSync`, asked again after a save. */
const configRereads = new Set<() => void>();

/** What `get_cloud_config` returns that the app's AeroCloud identity shows. */
interface CloudConfigRead {
  enabled: boolean;
  paused?: boolean;
  /** Paused because it waits for its account, not by the user: the worker runs. */
  waits_for_account?: boolean;
  cloud_name?: string;
  server_profile?: string;
  server_profile_id?: string | null;
  last_sync?: string | null;
  local_folder?: string;
  remote_folder?: string;
  public_url_base?: string | null;
  protocol_type?: string;
}

export function useCloudSync(options: UseCloudSyncOptions) {
  const { activityLog, humanLog, t, checkForUpdate, isAppLocked, windowLocked, account } = options;

  // Cloud state
  const [showCloudPanel, setShowCloudPanel] = useState(false);
  const [cloudSyncing, setCloudSyncing] = useState(false);
  const [isCloudActive, setIsCloudActive] = useState(false);
  const [isCloudPaused, setIsCloudPaused] = useState(false);
  // Paused or disabled, with the transfers of the running cycle still ending.
  const [cloudStopping, setCloudStopping] = useState(false);
  const [isCloudWaiting, setIsCloudWaiting] = useState(false);
  const [cloudServerName, setCloudServerName] = useState<string>('');
  const [cloudLastSync, setCloudLastSync] = useState<string | null>(null);
  const [cloudLocalFolder, setCloudLocalFolder] = useState<string>('');
  const [cloudRemoteFolder, setCloudRemoteFolder] = useState<string>('');
  // The saved profile AeroCloud syncs with, by id: the badges and the share
  // link are offered only on a connection made with it.
  const [cloudProfileId, setCloudProfileId] = useState<string | null>(null);
  const [cloudPublicUrlBase, setCloudPublicUrlBase] = useState<string>('');
  const [cloudProtocolType, setCloudProtocolType] = useState<string>('ftp');

  // Every read of the config takes the next number, and so does anything
  // that changes what the config says (a disable, a status event, a save,
  // the folder an AeroCloud open listed): a reply is applied only while its
  // read is the latest, so a read that started before the change cannot
  // bring the older identity back, and an older read cannot land over a
  // newer one.
  const latestRead = useRef(0);
  const rereadConfig = useRef<() => void>(() => {});
  // The folder an AeroCloud open listed, with the saved folder, local folder
  // and profile it was opened for. The server can name the saved folder
  // otherwise (a home reached through a symlink), and the rows, the badges
  // and the share link use the name it lists: a read of the same saved
  // target keeps that name, a read of anything else drops it.
  const openedFolder = useRef<{ savedFolder: string; localFolder: string; profileId: string; listedFolder: string } | null>(null);
  // The target of the read applied last (profile, saved and local folder):
  // an open of another target does not inherit that read's pause state,
  // name, last sync, sharing base or protocol.
  const appliedTarget = useRef<{ profileId: string | null; remoteFolder: string; localFolder: string } | null>(null);

  // The identity is set in these functions only, each from one source, and
  // each sets every field it owns: a field the source does not provide is
  // cleared, never left from an earlier configuration.
  // An accepted config read, with the profile id it selects.
  const applyConfigRead = (config: CloudConfigRead, profileId: string | null) => {
    const opened = openedFolder.current;
    const sameTarget = opened !== null && config.enabled
      && opened.savedFolder === (config.remote_folder || '')
      && opened.localFolder === (config.local_folder || '')
      && opened.profileId === profileId;
    if (!sameTarget) openedFolder.current = null;
    appliedTarget.current = { profileId, remoteFolder: config.remote_folder || '', localFolder: config.local_folder || '' };
    setIsCloudActive(config.enabled);
    setIsCloudPaused(Boolean(config.paused));
    setIsCloudWaiting(Boolean(config.waits_for_account));
    setCloudServerName(config.cloud_name || config.server_profile || '');
    setCloudLastSync(config.last_sync || null);
    setCloudLocalFolder(config.local_folder || '');
    setCloudRemoteFolder(sameTarget ? opened.listedFolder : config.remote_folder || '');
    setCloudProfileId(profileId);
    setCloudPublicUrlBase(config.public_url_base || '');
    setCloudProtocolType(config.protocol_type || 'ftp');
  };
  // No configuration: AeroCloud disabled.
  const applyNoConfig = () => {
    latestRead.current += 1;
    openedFolder.current = null;
    appliedTarget.current = null;
    setIsCloudActive(false);
    setIsCloudPaused(false);
    setIsCloudWaiting(false);
    setCloudServerName('');
    setCloudLastSync(null);
    setCloudLocalFolder('');
    setCloudRemoteFolder('');
    setCloudProfileId(null);
    setCloudPublicUrlBase('');
    setCloudProtocolType('ftp');
  };
  // A status event: what it says now, then the file read again.
  const applyStatusEvent = (status: { active: boolean; paused?: boolean; lastSync?: string }) => {
    setIsCloudActive(status.active);
    if (status.paused !== undefined) setIsCloudPaused(status.paused);
    if (status.lastSync !== undefined) setCloudLastSync(status.lastSync);
    rereadConfig.current();
  };
  // The folder an AeroCloud open listed for the saved folder it entered, on
  // the profile it connected with, then the file read again.
  const adoptOpenedCloudFolder = (opened: { remoteFolder: string; savedFolder: string; localFolder: string; profileId: string }) => {
    openedFolder.current = { savedFolder: opened.savedFolder, localFolder: opened.localFolder, profileId: opened.profileId, listedFolder: opened.remoteFolder };
    const applied = appliedTarget.current;
    if (!applied || applied.profileId !== opened.profileId || applied.remoteFolder !== opened.savedFolder || applied.localFolder !== opened.localFolder) {
      // Another target than the read applied last: what that read said
      // about its own target is not this one's, until the reread lands.
      appliedTarget.current = null;
      setIsCloudPaused(false);
      setCloudServerName('');
      setCloudLastSync(null);
      setCloudPublicUrlBase('');
      setCloudProtocolType('ftp');
    }
    setCloudRemoteFolder(opened.remoteFolder);
    setCloudLocalFolder(opened.localFolder);
    setCloudProfileId(opened.profileId);
    rereadConfig.current();
  };

  // Refs for callbacks to avoid stale closures without re-subscribing
  const callbacksRef = useRef({ activityLog, humanLog, t, checkForUpdate, cloudServerName, filePanels: options.filePanels, windowLocked, account });
  useLayoutEffect(() => { callbacksRef.current = { activityLog, humanLog, t, checkForUpdate, cloudServerName, filePanels: options.filePanels, windowLocked, account }; });
  // Shared per-window recovery notice session and retry driver across
  // `cloud_sync_complete` (`preserved_backups`), `cloud-sync-recovery-backup`
  // (`preservedBackups`), and mount-time `list_pending_cloud_recovery_backup_notices`.
  const recoveryNoticeSessionRef = useRef(createRecoveryNoticeSession());
  const recoveryAckDriverRef = useRef(
    createRecoveryNoticeAckDriver({
      session: recoveryNoticeSessionRef.current,
      ackFn: (notices: RecoveryBackupNotice[]) =>
        invoke<RecoveryBackupNotice[]>('ack_cloud_recovery_backup_notices', {
          notices,
        }),
    })
  );

  // Arm driver on mount and clear any pending retry timer strictly on unmount
  // (never cancelled by unrelated `activityLog.entries` updates).
  useEffect(() => {
    const driver = recoveryAckDriverRef.current;
    driver.activate();
    return () => {
      driver.dispose();
    };
  }, []);

  // Acknowledge recovery backup notices strictly AFTER React commits
  // `activityLog.entries` and only for notices still present in the 500-entry
  // ring buffer (evicted, overflow, or unconfirmed notices remain pending).
  useEffect(() => {
    void recoveryAckDriverRef.current.onCommittedEntries(activityLog.entries);
  }, [activityLog.entries]);

  // Told while nobody could read them, by the account they are for: recorded,
  // and so acknowledged, once the backend confirms that account is back.
  const heldBackups = useRef(new Map<number | null, RecoveryBackupNotice[]>());
  const noticesAccount = useRef(account);

  const recordRecoveryBackups = useCallback((backups: RecoveryBackupNotice[]) => {
    if (!Array.isArray(backups) || backups.length === 0) return;
    const { activityLog: al } = callbacksRef.current;
    const ingestResult = recoveryNoticeSessionRef.current.ingest(backups, al);
    // Only retry ACK synchronously for notices ALREADY committed in an
    // earlier render (`awaitingCommit === false`) when no new log row was
    // added. Retry timer scheduling is centralized in `recoveryAckDriverRef`.
    if (ingestResult.requeuedCommittedCount > 0) {
      void recoveryAckDriverRef.current.onRequeuedCommitted(al.entries);
    }
  }, []);

  // A cycle told them to `told`. The window learns of another account a moment
  // after the backend, and a cycle may end after the change: only the account
  // they are for sees them, and the backend keeps the others for theirs.
  const tellRecoveryBackups = useCallback((backups: RecoveryBackupNotice[], told: number | null) => {
    const { windowLocked: nobodyLooks, account: inWindow } = callbacksRef.current;
    if (nobodyLooks || inWindow === undefined) {
      heldBackups.current.set(told, [...heldBackups.current.get(told) ?? [], ...backups]);
    } else if (told === inWindow) {
      recordRecoveryBackups(backups);
    }
  }, [recordRecoveryBackups]);

  // Surface any durable recovery backup notices persisted before UI mount or
  // across a crash between SQLite intent retirement and event delivery. Asked
  // once the account in the window is known, and again for another one: each
  // sees, and so acknowledges, only its own.
  useEffect(() => {
    if (account === undefined || windowLocked) return;
    if (noticesAccount.current !== account) {
      if (noticesAccount.current !== undefined) recoveryNoticeSessionRef.current.startOver();
      noticesAccount.current = account;
    }
    let current = true;
    void invoke<RecoveryBackupNotice[] | null>('list_pending_cloud_recovery_backup_notices', { account })
      .then((pending) => {
        // `null`: another account is active, and the window is about to know.
        if (!current || pending === null) return;
        const held = heldBackups.current.get(account) ?? [];
        heldBackups.current.delete(account);
        recordRecoveryBackups([...held, ...pending]);
      })
      .catch((err) => {
        logger.debug('Failed to list pending cloud recovery backup notices:', err);
      });
    return () => { current = false; };
  }, [account, windowLocked, recordRecoveryBackups]);

  useEffect(() => {
    let mounted = true;
    const formatBytes = (bytes: number): string => {
      if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
      const units = ['B', 'KB', 'MB', 'GB', 'TB'];
      const exp = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
      const value = bytes / Math.pow(1024, exp);
      return `${value.toFixed(value >= 10 || exp === 0 ? 0 : 1)} ${units[exp]}`;
    };

    // Read the cloud config: on mount, after a settings save, and again on
    // every status event (a setup completing, a sync, a pause), so a setup
    // after a disable brings its profile and folders back without opening
    // the AeroCloud tab.
    const checkCloudConfig = async () => {
      const read = ++latestRead.current;
      const owns = () => read === latestRead.current;
      try {
        const config = await invoke<CloudConfigRead>('get_cloud_config');
        if (!owns()) return;
        // A config saved before it carried the profile id names the profile
        // only: it is resolved with the rule the AeroCloud tab and the backend
        // select it by (`selectAeroCloudProfile`), so the badges and the share
        // link are there before the tab is opened. An id it carries is kept as
        // saved. The whole read is applied once the id is known: the folders
        // and the link never show with the previous profile's id.
        let profileId: string | null = config.server_profile_id || null;
        if (config.enabled && !config.server_profile_id && config.server_profile) {
          const profiles = await loadSavedServerProfiles().catch(() => []);
          if (!owns()) return;
          profileId = selectAeroCloudProfile(profiles, null, config.server_profile)?.id ?? null;
        }
        applyConfigRead(config, config.enabled ? profileId : null);
      } catch (e) {
        console.error('Failed to check cloud config:', e);
      }
    };
    rereadConfig.current = () => { void checkCloudConfig(); };
    configRereads.add(rereadConfig.current);
    checkCloudConfig();

    // Debounce cloud sync status logs to avoid duplicates from React StrictMode
    let lastCloudLogStatus = '';
    let lastCloudLogTime = 0;
    let cloudSyncLogId: string | null = null;
    // The refused sign-ins already told: every cycle is refused again until
    // the user answers, and one notice is enough.
    let toldRefusedHosts = new Set<string>();

    // Listen for cloud sync status events: createTauriListener protects
    // against the orphan-listener race when cleanup fires before `listen()` resolves.
    const unlistenStatus = createTauriListener<{ status: string; message: string; finishing?: boolean }>('cloud-sync-status', (event) => {
      const { status, message } = event.payload;
      // Before the debounce: the end of a stop repeats its status.
      setCloudStopping(event.payload.finishing === true);
      const { activityLog: al, humanLog: hl, t: tr, cloudServerName: csn } = callbacksRef.current;
      logger.debug('Cloud status:', status, message);

      const now = Date.now();
      if (status === lastCloudLogStatus && now - lastCloudLogTime < 500) return;
      lastCloudLogStatus = status;
      lastCloudLogTime = now;

      if (status === 'active') {
        setCloudSyncing(false);
        applyStatusEvent({ active: true, paused: false, lastSync: new Date().toISOString() });
        // Don't update log here: cloud_sync_complete handles the summary log
        // to avoid duplicate entries. Just clear syncing state.
      } else if (status === 'idle') {
        setCloudSyncing(false);
        applyStatusEvent({ active: true });
      } else if (status === 'paused') {
        setCloudSyncing(false);
        applyStatusEvent({ active: true, paused: true });
      } else if (status === 'syncing') {
        setCloudSyncing(true);
        applyStatusEvent({ active: true, paused: false });
        if (!cloudSyncLogId) {
          cloudSyncLogId = hl.logRaw('activity.sync_start', 'INFO', { server: csn }, 'running');
        } else {
          al.updateEntry(cloudSyncLogId, {
            status: 'running',
            message: tr('activity.sync_start', { server: csn })
          });
        }
      } else if (status === 'error') {
        setCloudSyncing(false);
        console.error('Cloud sync error:', message);
        if (cloudSyncLogId) {
          al.updateEntry(cloudSyncLogId, {
            status: 'error',
            message: tr('activity.sync_error', { server: csn, message })
          });
          cloudSyncLogId = null;
        } else {
          hl.logRaw('activity.sync_error', 'ERROR', { server: csn, message }, 'error');
        }
      } else if (status === 'disabled') {
        setCloudSyncing(false);
        applyNoConfig();
      }
    });

    // Listen for tray menu events
    const unlistenMenu = createTauriListener<string>('menu-event', async (event) => {
      const action = event.payload;
      const { activityLog: al, checkForUpdate: cfu, t: tr } = callbacksRef.current;
      logger.debug('Tray menu action:', action);

      if (action === 'cloud_sync_now' || action === 'cloud_pause') {
        // Same rule as Open Cloud Folder: the tray rows start disabled when
        // AeroCloud is off. This refuses a click left over from a menu built
        // before the config changed.
        const config = await invoke<{ enabled: boolean }>('get_cloud_config').catch(() => null);
        if (!config?.enabled) {
          return;
        }
      }

      if (action === 'cloud_sync_now') {
        try {
          al.log('INFO', tr('cloud.manualSyncStarted'), 'success');
          const result = await invoke<string>('trigger_cloud_sync');
          al.log('INFO', result || 'AeroCloud synced', 'success');
        } catch (e) {
          al.log('INFO', tr('cloud.syncFailed', { error: String(e) }), 'error');
        }
      } else if (action === 'cloud_pause') {
        try {
          await invoke('stop_background_sync');
          logger.debug('Background sync paused from tray');
        } catch (e) {
          console.error('Failed to pause sync:', e);
        }
      } else if (action === 'cloud_open_folder') {
        try {
          const config = await invoke<{ enabled: boolean; local_folder: string }>('get_cloud_config');
          // Only meaningful when AeroCloud is configured: otherwise local_folder
          // is the unrealised default (~/AeroCloud) and opening a non-existent
          // path is pointless. The tray item starts disabled in this state; this
          // guards the stale-enabled case (config changed since the menu built).
          if (config.enabled && config.local_folder) {
            await invoke('open_in_file_manager', { path: config.local_folder });
          }
        } catch (e) {
          console.error('Failed to open cloud folder:', e);
        }
      } else if (action === 'check_update') {
        cfu(true);
      }
    });

    const unlistenRecoveryBackup = createTauriListener<{
      preservedBackups?: { originalPath: string; backupPath: string }[];
      account: number | null;
    }>('cloud-sync-recovery-backup', (event) => {
      const preservedBackups = Array.isArray(event.payload?.preservedBackups)
        ? event.payload.preservedBackups
        : [];
      tellRecoveryBackups(preservedBackups, event.payload.account);
    });

    // Listen for cloud sync completion: update the existing "Syncing..." log entry
    // instead of creating a duplicate. Clear cloudSyncLogId so the later 'active' status
    // event doesn't create yet another update.
    const unlistenSyncComplete = createTauriListener<{
      uploaded: number;
      downloaded: number;
      errors: string[];
      skipped_details?: { left_out?: boolean; deferred?: boolean }[];
      file_details?: { path: string; direction: string; size: number }[];
      preserved_backups?: { originalPath: string; backupPath: string }[];
      account: number | null;
      /** The pair the event is about; none at the end of a whole cycle. */
      review_scope?: string;
    }>('cloud_sync_complete', (event) => {
      const { activityLog: al, t: tr, account: inWindow } = callbacksRef.current;
      const result = event.payload;
      const hasErrors = result.errors.length > 0;
      // The names of the files are for the account whose cycle it was.
      const syncedFiles = Array.isArray(result.file_details) && result.account === inWindow ? result.file_details : [];
      const preservedBackups = Array.isArray(result.preserved_backups)
        ? result.preserved_backups
        : [];
      const details = undefined;
      const outcome = hasErrors
        ? tr('cloud.syncError', { count: result.errors.length.toString() })
        : tr('cloud.syncComplete', { uploaded: result.uploaded.toString(), downloaded: result.downloaded.toString() });
      const leftOut = (result.skipped_details ?? []).filter(entry => entry.left_out).length;
      const deferred = (result.skipped_details ?? []).filter(entry => entry.deferred).length;
      const msg = [
        outcome,
        ...(deferred > 0 ? [`${tr('syncPanel.reportSkipped')}: ${deferred}`] : []),
        ...(leftOut > 0 ? [tr('syncPanel.leftOut', { count: leftOut.toString() })] : []),
      ].join('. ');

      if (cloudSyncLogId) {
        al.updateEntry(cloudSyncLogId, {
          status: hasErrors ? 'error' : 'success',
          message: msg,
          details,
        });
        cloudSyncLogId = null;
      } else {
        al.log('INFO', msg, hasErrors ? 'error' : 'success', details);
      }

      tellRecoveryBackups(preservedBackups, result.account);

      // Only the end of a whole cycle, for the account in the window: the event
      // of one pair says nothing of a refusal another pair still has.
      const wholeCycle = result.review_scope === undefined && result.account === inWindow;
      const refused = wholeCycle
        ? new Set(result.errors.map(refusedCleartextHost).filter((host): host is string => !!host))
        : toldRefusedHosts;
      for (const host of refused) {
        if (toldRefusedHosts.has(host)) continue;
        window.dispatchEvent(new CustomEvent('aeroftp-toast', {
          detail: {
            type: 'warning',
            title: 'AeroCloud',
            message: tr('connection.cleartextAuthConfirm', { host }),
            important: true,
            action: { label: tr('common.open'), onClick: () => setShowCloudPanel(true) },
          },
        }));
      }
      toldRefusedHosts = refused;

      // Also emit per-file records for clearer activity browsing/copying
      if (!hasErrors && syncedFiles.length > 0) {
        const MAX_FILE_RECORDS = 30;
        const visibleFiles = syncedFiles.slice(0, MAX_FILE_RECORDS);

        for (const file of visibleFiles) {
          const isUpload = file.direction === 'upload';
          al.log(
            isUpload ? 'UPLOAD' : 'DOWNLOAD',
            `AeroCloud ${isUpload ? '↑' : '↓'} ${file.path}`,
            'success',
            formatBytes(file.size)
          );
        }

        if (syncedFiles.length > MAX_FILE_RECORDS) {
          al.log('INFO', `AeroCloud: +${syncedFiles.length - MAX_FILE_RECORDS} file records omitted`, 'success');
        }
      }

      const { filePanels } = callbacksRef.current;
      if (filePanels?.isConnected) filePanels.refreshRemote();
      filePanels?.refreshLocal();
    });

    const reread = rereadConfig.current;
    return () => {
      mounted = false;
      configRereads.delete(reread);
      rereadConfig.current = () => {};
      // A read still in flight belongs to this mount.
      latestRead.current += 1;
      unlistenStatus();
      unlistenMenu();
      unlistenRecoveryBackup();
      unlistenSyncComplete();
    };
  }, []);

  // Auto-start background sync only after vault is unlocked and not paused by
  // the user. A sync that waits for its account runs: it sees the account return.
  useEffect(() => {
    if (isAppLocked || !isCloudActive || (isCloudPaused && !isCloudWaiting)) return;

    const startSync = async () => {
      logger.debug('Vault unlocked and cloud enabled, starting background sync...');
      try {
        await invoke('start_background_sync');
        logger.debug('Background sync started');
      } catch (syncError) {
        logger.debug('Background sync start error (may already be running):', syncError);
      }
    };
    startSync();
  }, [isAppLocked, isCloudActive, isCloudPaused, isCloudWaiting]);

  return {
    showCloudPanel,
    setShowCloudPanel,
    cloudSyncing,
    cloudStopping,
    isCloudActive,
    isCloudPaused,
    cloudServerName,
    cloudLastSync,
    cloudLocalFolder,
    cloudRemoteFolder,
    cloudProfileId,
    cloudPublicUrlBase,
    cloudProtocolType,
    adoptOpenedCloudFolder,
  };
}
