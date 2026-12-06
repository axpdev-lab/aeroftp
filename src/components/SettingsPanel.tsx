// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { TID } from '../utils/testIds';
import * as React from 'react';
import { useState, useEffect, useCallback, useRef, useLayoutEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { pickFile, pickSave } from '../utils/pickPath';
import { sendNotification } from '@tauri-apps/plugin-notification';
import { X, Settings, Server, Upload, Download, Palette, FolderOpen, Wifi, FileCheck, Cloud, ExternalLink, Key, KeyRound, Clock, Shield, Lock, Eye, EyeOff, ShieldCheck, AlertCircle, CheckCircle2, MonitorCheck, Power, Sun, Moon, MoonStar, Leaf, Snowflake, Monitor, Image, Shapes, Info, Boxes, Share2, Users, Bell, ShieldOff } from 'lucide-react';
import { AeroShareContacts } from './AeroShare/AeroShareContacts';
import { CheckpointEndpoints } from './CheckpointEndpoints';
import { AeroSharePrivacySettings } from './AeroShare/AeroSharePrivacySettings';
import type { Theme } from '../hooks/useTheme';
import { useAppearance } from '../hooks/useAppearance';
import { isEscapeClaimed } from '../hooks/useGuardedClose';
import { AppearanceModeControls } from './settings/AppearanceModeControls';
import { useIconTheme } from '../hooks/useIconTheme';
import { getIconThemeProvider, type IconTheme } from '../utils/iconThemes';
import { enable as enableAutostart, disable as disableAutostart, isEnabled as isAutostartEnabled } from '@tauri-apps/plugin-autostart';
import { isKnownStartupTaskState, isMsixInstall, startupTaskEnabled, startupTaskHintKey, storeStartupTaskSet, storeStartupTaskState } from '../utils/storeAutostart';
import { ServerProfile } from '../types';
import { LanguageSelector } from './LanguageSelector';
import { PROVIDER_LOGOS } from './ProviderLogos';
import { ExportImportDialog } from './ExportImportDialog';
import { accountChangeGeneration } from '../utils/userPartitions';
import { KeystoreImportResultModal, KeystoreImportResult } from './KeystoreImportResultModal';
import { RepairMultiUserPanel } from './RepairMultiUserPanel';
import { GENERIC_BRIDGE_SOURCES, BRIDGE_FORMAT_EXTENSIONS } from './bridge/bridgeSources';
import { ConfirmDialog } from './Dialogs';
import { ImportExportIcon } from './icons/ImportExportIcon';
import { LOCK_SCREEN_PATTERNS } from './LockScreen';
import { APP_BACKGROUND_PATTERNS, APP_BACKGROUND_KEY, DEFAULT_APP_BACKGROUND } from '../utils/appBackgroundPatterns';
import { IMAGE_PREVIEW_BG_PRESETS, readImagePreviewBg, writeImagePreviewBg, resolveImagePreviewBgStyle, resolveImagePreviewBgHex } from '../utils/imagePreviewBg';
import { GuiPresentationSettings } from './settings/GuiPresentationSettings';
import { normalizeGuiPresentation, DEFAULT_GUI_PRESENTATION, type GuiPresentationSettings as GuiPreferences } from '../gui/presentation';
import { TotpSetup } from './TotpSetup';
import { PasswordStrengthBar } from './vault/PasswordStrengthBar';
import { PasswordMatchHint } from './common/PasswordMatchHint';
import { SettingsAeroCloudTab } from './settings/SettingsAeroCloudTab';
import { FileAssociationsPanel } from './settings/FileAssociationsPanel';
import { Checkbox } from './ui/Checkbox';
import { CustomIconsManager } from './CustomIconsManager';
import { useTranslation } from '../i18n';
import { logger } from '../utils/logger';
import { secureGetWithFallback } from '../utils/secureStorage';
import { loadOAuthClientCredentials } from '../utils/oauthClientCredentials';
import { keyReadFailure, notifyOAuthKeysUnavailable } from '../utils/oauthKeysMissing';
import { dispatchMasterPasswordChanged } from '../utils/masterPasswordEvents';
import { loadSavedServerProfilesWithAccount, readSavedServerProfilesForWrite, reloadRestoredServerProfilesWithAccount } from '../utils/serverProfileStore';
import { appendImportedProfiles } from './bridge/bridgeImportCommit';
import {
    DEFAULT_APP_FONT_FAMILY,
    DEFAULT_INTRO_HUB_ICON_SIZE,
    MAX_APP_FONT_SIZE,
    MAX_INTRO_HUB_ICON_SIZE,
    MIN_APP_FONT_SIZE,
    MIN_INTRO_HUB_ICON_SIZE,
    clampAppFontSize,
    clampIntroHubIconSize,
    normalizeAppFontFamily,
} from '../hooks/useSettings';
import { useStorageThresholds, DEFAULT_THRESHOLDS } from '../hooks/useStorageThresholds';
import { useUiTokens } from '../hooks/useUiTokens';
import { useMyServersDensity } from '../hooks/useMyServersDensity';
import { createTauriListener } from '../hooks/useTauriListener';
import { useDraggableModal } from '../hooks/useDraggableModal';
import {
    DEFAULT_SFTP_DOWNLOAD_PRESET,
    normalizeSftpDownloadPreset,
    type SftpDownloadPreset,
} from '../utils/sftpDownloadPresets';

import type { UpdateInfo } from '../hooks/useAutoUpdate';
import { useI18n, Language, AVAILABLE_LANGUAGES } from '../i18n';
import { openUrl } from '../utils/openUrl';
import { KeystoreImportPreview } from './KeystoreImportPreview';
import { decisionsPayload, defaultDecisions, type ProfileDecision, type ProfilePreview } from '../utils/keystoreImportPreview';
import { keystoreImportModalResult, keystoreImportSummary } from '../utils/keystoreImportSummary';

import { updateAppSettings } from '../utils/appSettings';
import { ConnectScope } from '../gui/connectScope';
import { bindSettingsScope } from '../gui/settingsScope';
import { GuiError } from '../gui/errors';
import { mergeAppSettingsDraft } from '../utils/appSettingsDraft';

// Operation types for activity log - must match useActivityLog.ts
type ActivityLogOperation = 'CONNECT' | 'DISCONNECT' | 'UPLOAD' | 'DOWNLOAD' | 'DELETE' | 'RENAME' | 'MOVE' | 'MKDIR' | 'NAVIGATE' | 'UPDATE' | 'ERROR' | 'INFO' | 'SUCCESS';

interface ActivityLogCallback {
    logRaw: (messageKey: string, operation: ActivityLogOperation, params: Record<string, string | number>, status: 'running' | 'success' | 'error') => void;
}

interface SettingsPanelProps {
    isOpen: boolean;
    onClose: () => void;
    onOpenCloudPanel?: () => void;
    onActivityLog?: ActivityLogCallback;
    initialTab?: TabId;
    /** Sub-tab to land on when initialTab is 'ui'. The panel stays mounted for
     *  the life of the app, so its sub-tab remembers the last visit; a caller
     *  that wants a specific pane has to say so. */
    initialAppearanceSubTab?: AppearanceSubTabId;
    /** Path of a .aeroftp-keystore opened via OS file association. When
     *  set (and the panel is open) the Backup tab is selected and the
     *  keystore is preloaded for import, so a double-clicked keystore
     *  lands on the key-entry screen (issue #214 pt.4a). */
    initialKeystoreImportPath?: string;
    onServersChanged?: () => void;
    theme?: Theme;
    setTheme?: (t: Theme) => void;
}

// Settings storage key
const SETTINGS_KEY = 'aeroftp_settings';
const SETTINGS_VAULT_KEY = 'app_settings';
const CUSTOM_FONT_VALUE = '__custom__';
const FOCUSABLE_SELECTOR = [
    'a[href]',
    'button:not([disabled])',
    'input:not([disabled])',
    'select:not([disabled])',
    'textarea:not([disabled])',
    '[tabindex]:not([tabindex="-1"])',
].join(',');

import { FONT_PRESETS } from '../utils/fontPresets';

const getSelectedFontPreset = (fontFamily: string) => {
    return FONT_PRESETS.find((preset) => preset.value === fontFamily);
};
const OAUTH_SETTINGS_KEY = 'aeroftp_oauth_settings';

interface OAuthSettings {
    googledrive: { clientId: string; clientSecret: string };
    dropbox: { clientId: string; clientSecret: string };
    onedrive: { clientId: string; clientSecret: string };
    box: { clientId: string; clientSecret: string };
    pcloud: { clientId: string; clientSecret: string };
    fourshared: { clientId: string; clientSecret: string };
    zohoworkdrive: { clientId: string; clientSecret: string };
    yandexdisk: { clientId: string; clientSecret: string };
}

const defaultOAuthSettings: OAuthSettings = {
    googledrive: { clientId: '', clientSecret: '' },
    dropbox: { clientId: '', clientSecret: '' },
    onedrive: { clientId: '', clientSecret: '' },
    box: { clientId: '', clientSecret: '' },
    pcloud: { clientId: '', clientSecret: '' },
    fourshared: { clientId: '', clientSecret: '' },
    zohoworkdrive: { clientId: '', clientSecret: '' },
    yandexdisk: { clientId: '', clientSecret: '' },
};

interface AppSettings {
    guiPresentation: GuiPreferences;
    // General
    defaultLocalPath: string;
    showHiddenFiles: boolean;
    confirmBeforeDelete: boolean;
    rememberLastFolder: boolean;
    doubleClickAction: 'preview' | 'download';
    /** How dates render app-wide (Modified column and every formatDate call).
     *  'localized' follows the app language; the rest are fixed patterns. */
    dateFormat: 'localized' | 'iso' | 'dmy' | 'mdy';
    // Connection
    timeoutSeconds: number;
    tlsVersion: 'auto' | '1.2' | '1.3';
    reconnectAttempts: number;
    reconnectDelay: number;
    ftpMode: 'passive' | 'active';
    /** AeroShare experimental master flag (P2P-GUI-DESIGN.md D-GUI-2). When
     *  false (default) every AeroShare surface is hidden. Read app-wide via
     *  {@link useAeroShareEnabled}. */
    aeroShareEnabled: boolean;
    /** "Send file to user" RECEIVE toggle. When on, the app runs a standing
     *  receive loop so friends can send files (one-shot, E2EE). Default OFF.
     *  Read app-wide via {@link useAeroShareReceiveSettings}. */
    aeroShareReceiving: boolean;
    /** OPT-IN: auto-accept incoming sends from SAVED friends (skip the prompt).
     *  Unknown senders always prompt. Default OFF (prompt everyone). */
    aeroShareAutoAcceptFriends: boolean;
    /** OPT-IN: fire an OS system notification for every received file (incl.
     *  auto-accepted ones), so the user knows even when AeroFTP is not focused.
     *  Default OFF. Read app-wide via {@link useAeroShareReceiveSettings}. */
    aeroShareNotifyOnReceive: boolean;
    // Transfers
    maxConcurrentTransfers: number;
    retryCount: number;
    /** Intra-file range parallelism per download. 0 = Auto. */
    downloadSegments: number;
    sftpDownloadPreset: SftpDownloadPreset;
    /** Transfer Queue staging gate. When true (default), transfers launch
     *  immediately on drag/drop or click. When false, transfers are parked
     *  in the queue panel as `staged` for prune-then-start workflows. */
    autoStartTransfers: boolean;
    verifyDownloadHash: boolean;
    // File Handling
    fileExistsAction: 'ask' | 'overwrite' | 'skip' | 'rename' | 'resume' | 'overwrite_if_newer' | 'overwrite_if_different' | 'skip_if_identical';
    preserveTimestamps: boolean;
    transferMode: 'auto' | 'ascii' | 'binary';
    // UI
    showStatusBar: boolean;
    showTransferProgress: boolean;
    compactMode: boolean;
    showSystemMenu: boolean;
    swapPanels: boolean;
    fontSize: number;
    fontFamily: string;
    cardLayout: 'compact' | 'detailed';
    introHubIconSize: number;
    /** Star (default) or heart marker for favourited servers, shared with the
     *  CLI profiles table via the app_settings vault key (#270). */
    favoriteMarker: 'star' | 'heart';
    /** Probe provider reachability (health dots) in the Add Services list/All
     *  view. Off skips all outbound probes there. Default on. */
    discoverHealthCheck: boolean;
    // Columns
    visibleColumns: string[];
    // File browser
    sortFoldersFirst: boolean;
    showFileExtensions: boolean;
    // Notifications
    showToastNotifications: boolean;
    // Privacy
    analyticsEnabled: boolean;
    warnSameNameEncrypted: boolean;
    // Startup
    launchOnStartup: boolean;
    startMinimizedOnAutostart: boolean;
    closeToTray: boolean;
    // Updates
    disableUpdateChecks: boolean;
}

const defaultSettings: AppSettings = {
    guiPresentation: DEFAULT_GUI_PRESENTATION,
    defaultLocalPath: '',
    showHiddenFiles: true, // Developer-first: show all files by default
    confirmBeforeDelete: true,
    rememberLastFolder: true,
    doubleClickAction: 'preview',
    dateFormat: 'localized',
    timeoutSeconds: 30,
    tlsVersion: 'auto',
    reconnectAttempts: 3,
    reconnectDelay: 5,
    ftpMode: 'passive',
    aeroShareEnabled: false,
    aeroShareReceiving: false,
    aeroShareAutoAcceptFriends: false,
    aeroShareNotifyOnReceive: false,
    maxConcurrentTransfers: 5,
    retryCount: 3,
    downloadSegments: 0,
    sftpDownloadPreset: DEFAULT_SFTP_DOWNLOAD_PRESET,
    autoStartTransfers: true,
    verifyDownloadHash: true,
    fileExistsAction: 'ask',
    preserveTimestamps: true,
    transferMode: 'auto',
    showStatusBar: true,
    showTransferProgress: true,
    compactMode: false,
    showSystemMenu: false,
    swapPanels: false,
    fontSize: 14,
    fontFamily: DEFAULT_APP_FONT_FAMILY,
    cardLayout: 'compact',
    introHubIconSize: DEFAULT_INTRO_HUB_ICON_SIZE,
    favoriteMarker: 'star',
    discoverHealthCheck: true,
    visibleColumns: ['name', 'size', 'type', 'permissions', 'modified'],
    sortFoldersFirst: true,
    showFileExtensions: true,
    showToastNotifications: false, // Default off - use Activity Log instead
    analyticsEnabled: false,
    warnSameNameEncrypted: false,
    launchOnStartup: false,
    startMinimizedOnAutostart: false,
    closeToTray: false,
    disableUpdateChecks: false,
};

type TabId = 'general' | 'connection' | 'aeroshare' | 'aerocloud' | 'cloudproviders' | 'transfers' | 'filehandling' | 'ui' | 'security' | 'backup' | 'privacy';
type AppearanceSubTabId = 'interface' | 'theme' | 'icons' | 'backgrounds';

// Check Update Button with loading animation and Activity Log support
interface CheckUpdateButtonProps {
    onActivityLog?: ActivityLogCallback;
}

const CheckUpdateButton: React.FC<CheckUpdateButtonProps> = ({ onActivityLog }) => {
    const t = useTranslation();
    const [isChecking, setIsChecking] = useState(false);

    const handleCheck = async () => {
        logger.debug('[CheckUpdateButton] handleCheck called');
        setIsChecking(true);

        // Log start of update check to Activity Log
        onActivityLog?.logRaw('activity.update_checking', 'UPDATE', { action: 'manual_check' }, 'running');

        try {
            logger.debug('[CheckUpdateButton] Invoking check_update...');
            const info = await invoke<UpdateInfo>('check_update');
            logger.debug('[CheckUpdateButton] Result:', info);

            if (info.has_update) {
                // Log update available to Activity Log
                onActivityLog?.logRaw(
                    'activity.update_available',
                    'UPDATE',
                    {
                        version: info.latest_version || 'unknown',
                        format: info.install_format,
                    },
                    'success'
                );

                try {
                    await sendNotification({
                        title: t('settings.updateAvailable'),
                        body: `AeroFTP v${info.latest_version} is ready (.${info.install_format})`,
                    });
                } catch {
                    alert(
                        t('settings.updateAvailableAlert', {
                            version: info.latest_version || '',
                            format: info.install_format || '',
                            url: info.download_url || 'https://github.com/axpdev-lab/aeroftp/releases/latest',
                        })
                    );
                }
            } else {
                // Log no update available to Activity Log
                onActivityLog?.logRaw(
                    'activity.update_uptodate',
                    'UPDATE',
                    {
                        version: info.current_version,
                    },
                    'success'
                );

                try {
                    await sendNotification({
                        title: t('settings.upToDate'),
                        body: t('settings.runningLatest', {
                            version: info.current_version,
                        }),
                    });
                } catch {
                    alert(t('settings.upToDateAlert', { version: info.current_version }));
                }
            }
        } catch (err) {
            console.error('[CheckUpdateButton] Update check failed:', err);
            // Log error to Activity Log
            onActivityLog?.logRaw('activity.update_error', 'UPDATE', { error: String(err) }, 'error');
            alert(t('settings.updateCheckFailedAlert', { error: String(err) }));
        } finally {
            setIsChecking(false);
        }
    };

    return (
        <button type="button" onClick={handleCheck} disabled={isChecking} className="px-4 py-2 bg-blue-100 dark:bg-blue-900 text-blue-700 dark:text-blue-300 rounded-lg text-sm hover:bg-blue-200 dark:hover:bg-blue-800 transition-colors flex items-center gap-2 disabled:opacity-50">
            <svg className={`w-4 h-4 ${isChecking ? 'animate-spin' : ''}`} fill="none" stroke="currentColor" viewBox="0 0 24 24">
                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M4 4v5h.582m15.356 2A8.001 8.001 0 004.582 9m0 0H9m11 11v-5h-.581m0 0a8.003 8.003 0 01-15.357-2m15.357 2H15" />
            </svg>
            {isChecking ? t('settings.checking') : t('settings.checkForUpdates')}
        </button>
    );
};

export const SettingsPanel: React.FC<SettingsPanelProps> = ({ isOpen, onClose, onOpenCloudPanel, onActivityLog, initialTab, initialAppearanceSubTab, initialKeystoreImportPath, onServersChanged, theme: appThemeProp = 'auto', setTheme: setAppTheme }) => {
    const { effectiveTheme: previewTheme, mode: appearanceMode } = useAppearance();
    const [activeTab, setActiveTab] = useState<TabId>((initialTab as string) === 'servers' ? 'backup' : initialTab || 'general');
    const [appearanceSubTab, setAppearanceSubTab] = useState<AppearanceSubTabId>('interface');
    const { iconTheme, setIconTheme } = useIconTheme();

    // Reset to initialTab when panel opens with a specific tab
    useEffect(() => {
        if (isOpen && initialTab) {
            setActiveTab((initialTab as string) === 'servers' ? 'backup' : initialTab);
            if (initialAppearanceSubTab) {
                setAppearanceSubTab(initialAppearanceSubTab);
            }
        }
    }, [isOpen, initialTab, initialAppearanceSubTab]);
    const [settings, setSettings] = useState<AppSettings>(defaultSettings);
    const settingsBase = useRef<AppSettings>(defaultSettings);
    const settingsDraft = useRef<AppSettings>(defaultSettings);
    useLayoutEffect(() => { settingsDraft.current = settings; }, [settings]);
    const panelOpen = useRef(isOpen);
    useLayoutEffect(() => { panelOpen.current = isOpen; }, [isOpen]);
    const settingsLoadRevision = useRef(0);
    const [portableMode, setPortableMode] = useState<boolean | null>(null);
    // Install source from portable_info; 'msix' drives the StartupTask commands
    // instead of the autostart plugin (the package manifest owns autostart).
    const [installFormat, setInstallFormat] = useState<string | null>(null);
    const [autostartHintKey, setAutostartHintKey] = useState<string | null>(null);
    const autostartAtOpen = useRef<boolean | null>(null);
    const autostartEditRevision = useRef(0);
    // Counts completed OS autostart writes: a post-import read that started
    // before one of them is discarded whole, whatever the edit revision.
    const autostartOsWriteCount = useRef(0);
    // Whether the user changed the autostart checkbox since the panel opened:
    // Save Changes writes the OS state only for such an edit.
    const autostartTouched = useRef(false);
    const [oauthSettings, setOauthSettings] = useState<OAuthSettings>(defaultOAuthSettings);
    const oauthEdits = useRef<Partial<Record<keyof OAuthSettings, { clientId?: boolean; clientSecret?: boolean }>>>({});
    const [servers, setServers] = useState<ServerProfile[]>([]);
    // The account `servers` was read under, captured in that read; the export
    // dialog sends it so the backend refuses the export on an account switch.
    const [serversAccountId, setServersAccountId] = useState<number | null>(null);
    const [showExportImport, setShowExportImport] = useState(false);
    // #270 Backup table: starting mode handed to ExportImportDialog so a table
    // cell opens straight into the right action. Undefined = unified landing.
    const [exportImportInitialMode, setExportImportInitialMode] = useState<'export' | 'import' | 'bridge-import' | 'bridge-export' | undefined>(undefined);
    // #270 Backup table: reveal the inline Vault Backup (keystore) panel below
    // the table when the user picks the Full Backup row. Null keeps it collapsed.
    const [keystoreAction, setKeystoreAction] = useState<'export' | 'import' | null>(null);

    // F-012 W1/W2: post-import summary modal (restart prompt + cross-machine warning).
    const [keystoreImportResult, setKeystoreImportResult] = useState<KeystoreImportResult | null>(null);
    const [nativeRsyncCompiled, setNativeRsyncCompiled] = useState<boolean | null>(null);
    const [nativeRsyncMode, setNativeRsyncMode] = useState<'auto' | 'classic' | 'native'>('auto');
    // Z.4.5 R2: classic rsync binary availability. When false we
    // disable the "Classic" chip in the mode toggle so the user does
    // not persist a mode this machine cannot honor (typical Windows
    // install without WSL/cygwin/scoop). The PATH walk happens
    // backend-side via `native_rsync_classic_available`.
    const [classicRsyncAvailable, setClassicRsyncAvailable] = useState<boolean>(true);
    const [classicRsyncPath, setClassicRsyncPath] = useState<string | null>(null);
    const modalDrag = useDraggableModal();
    const panelRef = useRef<HTMLDivElement | null>(null);
    // G110: the Full Backup row reveals its panel further down the settings
    // page instead of opening a modal, and nothing took the user there. The
    // click read as a no-op to the person who knows this app best, which is
    // the shape of defect that functional tests cannot see: the command
    // worked, the feedback did not.
    const keystorePanelRef = useRef<HTMLDivElement | null>(null);
    const sidebarButtonRefs = useRef<Array<HTMLButtonElement | null>>([]);

    // G110: bring the revealed keystore panel into view and move the focus to
    // it. The scroll is what a sighted user was missing; the focus is what a
    // keyboard user was missing, and today they received no signal at all,
    // neither visual nor focus. The other two rows of the same table open a
    // centred dialog, so only this row needed it.
    useEffect(() => {
        if (keystoreAction === null) return;
        const panel = keystorePanelRef.current;
        if (!panel) return;
        panel.scrollIntoView({ behavior: 'smooth', block: 'start' });
        panel.focus({ preventScroll: true });
    }, [keystoreAction]);
    const appearanceSubTabRefs = useRef<Array<HTMLButtonElement | null>>([]);

    useEffect(() => {
        invoke<boolean>('native_rsync_feature_compiled')
            .then(setNativeRsyncCompiled)
            .catch((error) => {
                logger.error('Failed to probe native rsync feature:', error);
                setNativeRsyncCompiled(false);
            });
    }, []);

    useEffect(() => {
        if (!isOpen || nativeRsyncCompiled !== true) {
            return;
        }

        invoke<'auto' | 'classic' | 'native'>('native_rsync_mode_get')
            .then((mode) => {
                if (mode === 'auto' || mode === 'classic' || mode === 'native') {
                    setNativeRsyncMode(mode);
                }
            })
            .catch((error) => {
                logger.error('Failed to load native rsync setting:', error);
            });

        // Z.4.5 R2: probe classic rsync binary availability so the
        // mode toggle disables the Classic chip when the machine
        // cannot honor it (typical Windows install).
        invoke<{ available: boolean; path: string | null }>('native_rsync_classic_available')
            .then(({ available, path }) => {
                setClassicRsyncAvailable(available);
                setClassicRsyncPath(path);
            })
            .catch((error) => {
                logger.error('Failed to probe classic rsync availability:', error);
                // Pessimistic default: assume not available so user is
                // never able to persist a broken state. The CLI can
                // still set classic from a shell on this machine if
                // they really want.
                setClassicRsyncAvailable(false);
            });
    }, [isOpen, nativeRsyncCompiled]);

    const [hasChanges, setHasChanges] = useState(false);
    const [saveState, setSaveState] = useState<'idle' | 'saving' | 'saved'>('idle');

    // Master Password state
    const [masterPasswordStatus, setMasterPasswordStatus] = useState<{
        is_set: boolean;
        is_locked: boolean;
        timeout_seconds: number;
    } | null>(null);
    const [newMasterPassword, setNewMasterPassword] = useState('');
    const [confirmMasterPassword, setConfirmMasterPassword] = useState('');
    const [currentMasterPassword, setCurrentMasterPassword] = useState('');
    const [autoLockTimeout, setAutoLockTimeout] = useState(0); // minutes (0 = disabled)
    const [aeroVaultOverlayTimeoutMin, setAeroVaultOverlayTimeoutMin] = useState<number>(30);
    const { thresholds: storageThresholds, setThresholds: setStorageThresholds } = useStorageThresholds();
    const { density: myServersDensity, setDensity: setMyServersDensity } = useMyServersDensity();
    const [showMasterPassword, setShowMasterPassword] = useState(false);
    const [masterPasswordError, setMasterPasswordError] = useState('');
    const [showOAuthSecrets, setShowOAuthSecrets] = useState(false);

    // TOTP 2FA state
    const [showTotpSetup, setShowTotpSetup] = useState(false);
    const [totpEnabled, setTotpEnabled] = useState(false);
    const [totpDisableCode, setTotpDisableCode] = useState('');
    const [totpDisableError, setTotpDisableError] = useState('');
    const [showTotpDisable, setShowTotpDisable] = useState(false);

    const [masterPasswordSuccess, setMasterPasswordSuccess] = useState('');
    const [isSettingPassword, setIsSettingPassword] = useState(false);
    const [passwordBtnState, setPasswordBtnState] = useState<'idle' | 'encrypting' | 'done'>('idle');

    // Vault Backup state
    const [vaultEntriesCount, setVaultEntriesCount] = useState(0);
    const [keystoreExportPassword, setKeystoreExportPassword] = useState('');
    const [keystoreExportConfirm, setKeystoreExportConfirm] = useState('');
    const [showKeystoreExportPassword, setShowKeystoreExportPassword] = useState(false);
    const [keystoreExporting, setKeystoreExporting] = useState(false);
    /** v3.7.8: 'full' captures vault + SQLite DBs + plugins + localStorage,
     *  'vault_only' falls back to the slim pre-v3.7.8 export for users who
     *  just want to move credentials between machines without dragging
     *  chat history and caches along.
     */
    const [keystoreExportMode, setKeystoreExportMode] = useState<'full' | 'vault_only'>('full');
    const [keystoreImporting, setKeystoreImporting] = useState(false);
    const [keystoreImportPassword, setKeystoreImportPassword] = useState('');
    const [showKeystoreImportPassword, setShowKeystoreImportPassword] = useState(false);
    const [keystoreImportMerge, setKeystoreImportMerge] = useState<'skip_existing' | 'overwrite'>('skip_existing');
    // #347: per-profile preview of the import and the user's choice for each
    // change. Cleared whenever the file, password or merge strategy changes,
    // so the decisions sent always belong to the preview on screen.
    const [keystorePreview, setKeystorePreview] = useState<ProfilePreview | null>(null);
    const [keystoreDecisions, setKeystoreDecisions] = useState<Record<string, ProfileDecision>>({});
    const [keystorePreviewing, setKeystorePreviewing] = useState(false);
    const [keystoreMetadata, setKeystoreMetadata] = useState<{
        exportDate: string;
        aeroftpVersion: string;
        entriesCount: number;
        categories: {
            serverCredentials: number;
            serverProfiles: number;
            aiKeys: number;
            oauthTokens: number;
            configEntries: number;
        };
    } | null>(null);
    const [keystoreImportFilePath, setKeystoreImportFilePath] = useState<string | null>(null);
    // A preview answers the inputs it was asked with: a change bumps the
    // generation, so a preview still in flight for the old inputs is dropped.
    const keystorePreviewGenRef = useRef(0);
    useEffect(() => {
        keystorePreviewGenRef.current += 1;
        setKeystorePreview(null);
        setKeystoreDecisions({});
        setKeystorePreviewing(false);
    }, [keystoreImportFilePath, keystoreImportPassword, keystoreImportMerge]);
    const [keystoreMessage, setKeystoreMessage] = useState<{
        type: 'success' | 'error' | 'info';
        text: string;
    } | null>(null);
    const [keystoreImportProgress, setKeystoreImportProgress] = useState<{
        phase: string;
        current: number;
        total: number;
    } | null>(null);
    const [vaultCategories, setVaultCategories] = useState<{
        serverCredentials: number;
        serverProfiles: number;
        aiKeys: number;
        oauthTokens: number;
        configEntries: number;
    } | null>(null);
    const [removePasswordConfirm, setRemovePasswordConfirm] = useState(false);
    const keystoreImportProgressCleanupRef = React.useRef<(() => void) | null>(null);

    const clearKeystoreImportProgressListener = useCallback(() => {
        if (keystoreImportProgressCleanupRef.current) {
            keystoreImportProgressCleanupRef.current();
            keystoreImportProgressCleanupRef.current = null;
        }
    }, []);

    // #214 pt.4a: load a keystore by path. Shared by the Choose-File
    // button (after the OS dialog) and by the file-association deep link
    // so a double-clicked .aeroftp-keystore reaches the same import /
    // key-entry UI. Reading metadata is what renders that screen.
    const loadKeystoreFromPath = useCallback(async (path: string) => {
        setKeystoreMessage(null);
        try {
            const meta = await invoke<{
                exportDate: string;
                aeroftpVersion: string;
                entriesCount: number;
                categories: {
                    serverCredentials: number;
                    serverProfiles: number;
                    aiKeys: number;
                    oauthTokens: number;
                    configEntries: number;
                };
            }>('read_keystore_metadata', { filePath: path });
            setKeystoreMetadata(meta);
            setKeystoreImportFilePath(path);
        } catch (err) {
            setKeystoreMessage({ type: 'error', text: String(err) });
        }
    }, []);

    // #214 pt.4a: opened via a double-clicked .aeroftp-keystore. Jump to
    // the Backup tab and preload the file so the user lands on the
    // key-entry screen instead of a bare window.
    const keystoreDeepLinkRef = useRef<string | null>(null);
    useEffect(() => {
        if (!isOpen) {
            keystoreDeepLinkRef.current = null;
            return;
        }
        if (
            initialKeystoreImportPath &&
            keystoreDeepLinkRef.current !== initialKeystoreImportPath
        ) {
            keystoreDeepLinkRef.current = initialKeystoreImportPath;
            setActiveTab('backup');
            // Reveal the inline keystore panel: a double-clicked .aeroftp-keystore
            // arrives for import, so the #270 reveal-inline gate must be open.
            setKeystoreAction('import');
            void loadKeystoreFromPath(initialKeystoreImportPath);
        }
    }, [isOpen, initialKeystoreImportPath, loadKeystoreFromPath]);

    // i18n hook
    const { language, setLanguage, t, availableLanguages } = useI18n();
    const selectedFontPreset = getSelectedFontPreset(settings.fontFamily);
    const fontSelectValue = selectedFontPreset?.value ?? CUSTOM_FONT_VALUE;
    const previewFontFamily = normalizeAppFontFamily(settings.fontFamily);

    // UI token overrides (docs/UI-TOKENS.md). loadOnMount is false: App already
    // loads the file at startup, and re-reading it here would re-log the same
    // rejections to the activity log on every panel open. The counts are shared
    // with the App instance, and reload()/reset() update both.
    const uiTokens = useUiTokens({ loadOnMount: false });

    // Reveal <config_dir>/ui-tokens.json in the OS file manager, writing the
    // documented-defaults example first when the file does not exist yet.
    const handleOpenUiTokensFile = useCallback(async () => {
        try {
            // Through the backend: the fs plugin cannot reach the data root, see
            // the comment on `read_ui_tokens_file` in lib.rs.
            const path = await invoke<string>('ensure_ui_tokens_file');
            await invoke('open_in_file_manager', { path });
        } catch (err) {
            logger.error('[SettingsPanel] Failed to open ui-tokens.json', err);
        }
    }, []);

    useEffect(() => {
        let disposed = false;
        invoke<{ is_portable: boolean; install_format?: string }>('portable_info')
            .then(info => {
                if (disposed) return;
                setPortableMode(info.is_portable);
                setInstallFormat(info.install_format ?? null);
            })
            .catch(e => logger.debug('Portable mode detection failed:', e));
        return () => { disposed = true; };
    }, []);

    // Load settings on open
    useEffect(() => {
        if (isOpen) {
            let disposed = false;
            oauthEdits.current = {};
            const revision = ++settingsLoadRevision.current;
            (async () => {
                try {
                    const scope = await bindSettingsScope(new ConnectScope(() => { if (disposed || !panelOpen.current) throw new GuiError('lease_interrupted'); }));
                    const saved = await scope.step(() => secureGetWithFallback<AppSettings>(SETTINGS_VAULT_KEY, SETTINGS_KEY));
                    if (saved && settingsLoadRevision.current === revision) {
                        const normalizedSettings = {
                            ...defaultSettings,
                            ...saved,
                            guiPresentation: normalizeGuiPresentation(saved.guiPresentation),
                            fontSize: clampAppFontSize(saved.fontSize ?? defaultSettings.fontSize),
                            fontFamily: normalizeAppFontFamily(saved.fontFamily ?? defaultSettings.fontFamily),
                            introHubIconSize: clampIntroHubIconSize(saved.introHubIconSize ?? defaultSettings.introHubIconSize),
                            sftpDownloadPreset: normalizeSftpDownloadPreset(saved.sftpDownloadPreset),
                            // The OS is the source of truth for autostart: a saved
                            // value read after the OS state must not replace it.
                            launchOnStartup: autostartAtOpen.current ?? saved.launchOnStartup ?? defaultSettings.launchOnStartup,
                        };
                        settingsBase.current = normalizedSettings;
                        setSettings(normalizedSettings);
                        // Opening the dialog reads preferences; migration must not rewrite a stale snapshot.
                    }

                    // Load servers from the active user's vault partition, with
                    // the account id captured in the same read. A locked vault
                    // (STORE_NOT_READY / USER_LOCKED) must not abort the rest of
                    // the settings init below: servers stay empty and the vault /
                    // account status still loads.
                    try {
                        const vaultRead = await loadSavedServerProfilesWithAccount();
                        setServers(vaultRead.profiles);
                        setServersAccountId(vaultRead.userId ?? null);
                    } catch {
                        setServers([]);
                        setServersAccountId(null);
                    }

                    // Resolve modern and legacy app pairs inside the vault only.
                    const loadOAuthFromStore = async () => {
                        const providers = ['googledrive', 'dropbox', 'onedrive', 'box', 'pcloud', 'fourshared', 'zohoworkdrive', 'yandexdisk'] as const;
                        const loaded = { ...defaultOAuthSettings };
                        let reportedReadFailure = false;
                        for (const p of providers) {
                            try {
                                loaded[p] = await scope.step(() => loadOAuthClientCredentials(p));
                            } catch (error) {
                                scope.assert();
                                if (!reportedReadFailure) {
                                    notifyOAuthKeysUnavailable(t, p, keyReadFailure(error));
                                    reportedReadFailure = true;
                                }
                            }
                        }
                        scope.assert();
                        setOauthSettings(previous => {
                            const next = { ...loaded };
                            for (const p of providers) {
                                for (const field of ['clientId', 'clientSecret'] as const) {
                                    if (oauthEdits.current[p]?.[field]) next[p] = { ...next[p], [field]: previous[p][field] };
                                }
                            }
                            return next;
                        });
                    };
                    await loadOAuthFromStore();

                    // Load credential store status
                    invoke<{
                        master_mode: boolean;
                        is_locked: boolean;
                        timeout_seconds: number;
                        accounts_count?: number;
                        categories?: {
                            serverCredentials: number;
                            serverProfiles: number;
                            aiKeys: number;
                            oauthTokens: number;
                            configEntries: number;
                        };
                    }>('get_credential_store_status')
                        .then((status) => {
                            setMasterPasswordStatus({
                                is_set: status.master_mode,
                                is_locked: status.is_locked,
                                timeout_seconds: Number(status.timeout_seconds),
                            });
                            if (status.timeout_seconds > 0) {
                                setAutoLockTimeout(Math.floor(Number(status.timeout_seconds) / 60));
                            }
                            invoke<number>('aerovault_overlay_get_idle_timeout')
                                .then((secs) => setAeroVaultOverlayTimeoutMin(Math.max(1, Math.round(secs / 60))))
                                .catch(() => { /* keep default */ });
                            if (typeof status.accounts_count === 'number') {
                                setVaultEntriesCount(status.accounts_count);
                            }
                            if (status.categories) {
                                setVaultCategories(status.categories);
                            }
                        })
                        .catch(console.error);

                    // Load TOTP 2FA status
                    invoke<boolean>('totp_status')
                        .then((enabled) => setTotpEnabled(enabled))
                        .catch(() => setTotpEnabled(false));
                } catch {}
            })();
            return () => { disposed = true; };
        }
    }, [isOpen]);

    useEffect(() => {
        autostartAtOpen.current = null;
        autostartTouched.current = false;
        setAutostartHintKey(null);
        if (!isOpen || portableMode !== false) return;
        let disposed = false;
        const revision = autostartEditRevision.current;
        const msix = isMsixInstall(installFormat);
        const read = msix
            ? storeStartupTaskState().then(info => {
                // An unreadable or out-of-range ("unknown") state is not
                // "disabled": leave the checkbox untouched. The hint rides
                // along with the value and is published only after the
                // revision guard below, so a stale read cannot overwrite the
                // hint of a newer edit.
                const known = !!info && isKnownStartupTaskState(info.state);
                return {
                    hintKey: known ? startupTaskHintKey(info!.state) : null,
                    enabled: known ? startupTaskEnabled(info!.state) : null,
                };
              })
            : isAutostartEnabled()
                .then(enabled => ({ hintKey: null as string | null, enabled: enabled as boolean | null }))
                .catch(() => ({ hintKey: null as string | null, enabled: null as boolean | null }));
        read
            .then(({ hintKey, enabled }) => {
                // A checkbox edit or an import refresh made during the read is newer.
                if (disposed || autostartEditRevision.current !== revision) return;
                if (enabled === null || enabled === undefined) {
                    // On the Store build an unreadable or "unknown" StartupTask
                    // state must not look like "disabled": surface the already
                    // translated Unknown label and keep the checkbox usable for
                    // an explicit choice. The next successful read or save
                    // republishes the verified value and clears this hint.
                    if (msix) setAutostartHintKey('settings.fileAssociationUnknown');
                    return;
                }
                setAutostartHintKey(hintKey);
                autostartAtOpen.current = enabled;
                setSettings(prev => ({ ...prev, launchOnStartup: enabled }));
            })
            .catch(e => logger.debug('Autostart status check failed:', e));
        return () => { disposed = true; };
    }, [isOpen, portableMode, installFormat]);

    useEffect(() => {
        if (isOpen) return;
        clearKeystoreImportProgressListener();
        setKeystoreImporting(false);
        setKeystoreImportProgress(null);
    }, [clearKeystoreImportProgressListener, isOpen]);

    // Live-sync the panel's local `settings` state with global font-size
    // changes from useFontSizeShortcuts (Ctrl+-/=/0). Without this listener
    // the Font Size range slider stays frozen at the value loaded when the
    // panel was opened, even though App.tsx has already applied the new size.
    // We deliberately merge the incoming detail into the existing state to
    // avoid clobbering pending user edits to other fields.
    useEffect(() => {
        if (!isOpen) return;
        const onSettingsChanged = (e: Event) => {
            const detail = (e as CustomEvent<Partial<AppSettings>>).detail;
            if (!detail || typeof detail !== 'object') return;
            ++settingsLoadRevision.current;
            const base = settingsBase.current;
            const latest: AppSettings = { ...base, ...detail };
            settingsBase.current = latest;
            setSettings(prev => {
                const merged = mergeAppSettingsDraft(base, prev, latest);
                if (typeof merged.fontSize === 'number') {
                    merged.fontSize = clampAppFontSize(merged.fontSize);
                }
                if (typeof merged.fontFamily === 'string') {
                    merged.fontFamily = normalizeAppFontFamily(merged.fontFamily);
                }
                if (merged.introHubIconSize !== undefined) {
                    merged.introHubIconSize = clampIntroHubIconSize(merged.introHubIconSize);
                }
                return merged;
            });
        };
        window.addEventListener('aeroftp-settings-changed', onSettingsChanged);
        return () => window.removeEventListener('aeroftp-settings-changed', onSettingsChanged);
    }, [isOpen]);

    useEffect(() => {
        return () => {
            clearKeystoreImportProgressListener();
        };
    }, [clearKeystoreImportProgressListener]);

    const flashSaved = () => {
        setSaveState('saving');
        setTimeout(() => setSaveState('saved'), 800);
        setTimeout(() => setSaveState('idle'), 1800);
    };

    const handleSave = async () => {
        if (saveState === 'saving') return; // prevent double-click
        setSaveState('saving');
        const base = settingsBase.current;
        const captured = { ...settings, guiPresentation: normalizeGuiPresentation(settings.guiPresentation), fontSize: clampAppFontSize(settings.fontSize),
            fontFamily: normalizeAppFontFamily(settings.fontFamily), introHubIconSize: clampIntroHubIconSize(settings.introHubIconSize) };
        // Capture the autostart edit revision and touched flag together with
        // the draft: an edit made during the OAuth awaits below is newer than
        // the captured draft and must not be written under this revision.
        const autostartRevisionAtCapture = autostartEditRevision.current;
        const autostartTouchedAtCapture = autostartTouched.current;
        try {
            const scope = await bindSettingsScope(new ConnectScope(() => { if (!panelOpen.current) throw new GuiError('lease_interrupted'); }));
            // A partition that cannot be read refuses the save. The list itself is
            // not written back: General settings do not change it, and a write
            // would fail on, or invalidate, another window's save.
            await readSavedServerProfilesForWrite();
            const committed = await updateAppSettings(existing => mergeAppSettingsDraft(base, captured,
                { ...base, ...(existing || {}) }) as unknown as Record<string, unknown>, scope, true) as unknown as AppSettings;
            settingsBase.current = committed;
            setSettings(current => mergeAppSettingsDraft(captured, current, committed));
            // Save OAuth secrets to secure credential store sequentially (avoid vault write races)
            const providers = ['googledrive', 'dropbox', 'onedrive', 'box', 'pcloud', 'fourshared', 'zohoworkdrive', 'yandexdisk'] as const;
            for (const p of providers) {
                const creds = oauthSettings[p];
                // A field the user emptied is stored empty, which readers take as no
                // value; one that was always empty stays out of the vault.
                const edited = oauthEdits.current[p];
                const clientId = creds.clientId || edited?.clientId ? creds.clientId : null;
                const clientSecret = creds.clientSecret || edited?.clientSecret ? creds.clientSecret : null;
                if (clientId !== null || clientSecret !== null) {
                    // A failure reaches the save's own handler: the panel stays open
                    // with the edit, and Save tries again.
                    await invoke('store_oauth_app', { provider: p, clientId, clientSecret });
                }
            }
            // Remove legacy OAuth settings from localStorage
            localStorage.removeItem(OAUTH_SETTINGS_KEY);
            // Apply system menu setting immediately
            invoke('toggle_menu_bar', { visible: captured.showSystemMenu });
            // Only a checkbox edit writes the OS state, and only when it differs
            // from the state read at open; with no state read (the read failed)
            // the edit is applied as it is.
            // A failed or OS-refused autostart change must not be reported
            // as a successful save: the other preferences stay persisted,
            // but the panel stays open with the error feedback.
            let autostartFailed = false;
            let autostartFailureMessage: string | null = null;
            if (portableMode === false && autostartTouchedAtCapture && captured.launchOnStartup !== autostartAtOpen.current) {
                const revision = autostartRevisionAtCapture;
                try {
                    if (isMsixInstall(installFormat)) {
                        // Store build: drive the manifest StartupTask; the OS may
                        // refuse (DisabledByUser/Policy), which the hint shows.
                        // A failed command throws: the catch below re-reads the
                        // real OS state instead of reporting "disabled".
                        const state = await storeStartupTaskSet(captured.launchOnStartup);
                        if (!isKnownStartupTaskState(state)) throw new Error(`unknown StartupTask state "${state}"`);
                        const enabled = startupTaskEnabled(state);
                        autostartAtOpen.current = enabled;
                        autostartOsWriteCount.current++;
                        if (autostartEditRevision.current === revision) {
                            setAutostartHintKey(startupTaskHintKey(state));
                            setSettings((prev) => ({ ...prev, launchOnStartup: enabled }));
                        }
                        // The OS answered but with a different state than
                        // requested: a refusal of this single choice, not a
                        // successful toggle.
                        if (enabled !== captured.launchOnStartup) {
                            autostartFailed = true;
                            const hintKey = startupTaskHintKey(state);
                            // Specific hint when one exists; otherwise the generic
                            // Store autostart description with the existing
                            // saveFailed title. The raw state goes to the debug log.
                            autostartFailureMessage = hintKey ? t(hintKey) : t('settings.autostartStoreDesc');
                            logger.debug('Autostart refused by the OS, state:', state);
                        }
                    } else {
                        if (captured.launchOnStartup) {
                            await enableAutostart();
                        } else {
                            await disableAutostart();
                        }
                        autostartAtOpen.current = captured.launchOnStartup;
                        autostartOsWriteCount.current++;
                    }
                } catch (e) {
                    logger.debug('Autostart toggle failed:', e);
                    autostartFailed = true;
                    autostartFailureMessage = e instanceof Error ? e.message : String(e);
                    // Re-read the OS state after a failure, but keep an
                    // unreadable state distinct from "disabled": never
                    // overwrite a known state with a default.
                    const msix = isMsixInstall(installFormat);
                    const info = msix ? await storeStartupTaskState() : null;
                    const known = msix && !!info && isKnownStartupTaskState(info!.state);
                    const actual = msix
                        ? known ? startupTaskEnabled(info!.state) : null
                        : await isAutostartEnabled().catch(() => null);
                    autostartAtOpen.current = actual;
                    // A recovery re-read after a write error is authoritative too:
                    // bump the OS write count so a stale import read cannot win.
                    autostartOsWriteCount.current++;
                    if (autostartEditRevision.current === revision) {
                        if (msix) setAutostartHintKey(startupTaskHintKey(known ? info!.state : null));
                        if (actual !== null) {
                            setSettings((prev) => ({ ...prev, launchOnStartup: actual }));
                        }
                    }
                }
            }
            // Keep edits made while saving; only the captured draft has been persisted.
            const stillEdited = JSON.stringify(settingsDraft.current) !== JSON.stringify(committed);
            // A failed autostart write whose recovery re-read is inconclusive
            // (unknown OS state) leaves the change unpersisted: keep the panel
            // dirty so Save stays enabled and the user can retry.
            setHasChanges(stillEdited || (autostartFailed && autostartAtOpen.current === null));
            if (autostartFailed) {
                // Same feedback path as a failed save, but the preferences
                // already committed stay saved and the panel stays open.
                window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                    detail: { type: 'error', title: t('toast.saveFailed'), message: autostartFailureMessage ?? '', important: true },
                }));
                setSaveState('idle');
            } else {
                setSaveState('saved');
                // Brief "saved" feedback then close
                setTimeout(() => {
                    setSaveState('idle');
                    if (!stillEdited) onClose();
                }, 600);
            }
        } catch (e) {
            logger.warn('Settings save failed:', e);
            window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                detail: { type: 'error', title: t('toast.saveFailed'), message: String(e), important: true },
            }));
            setSaveState('idle');
        }
    };

    const updateSetting = <K extends keyof AppSettings>(key: K, value: AppSettings[K]) => {
        ++settingsLoadRevision.current;
        if (key === 'launchOnStartup') {
            autostartEditRevision.current++;
            autostartTouched.current = true;
        }
        setSettings((prev) => ({ ...prev, [key]: value }));
        setHasChanges(true);
    };

    // #270 Backup table: open the unified Export/Import dialog in a given mode.
    // Undefined opens the landing (Import Any), which detects every source.
    const openExportImport = (mode?: 'export' | 'import' | 'bridge-import' | 'bridge-export') => {
        setExportImportInitialMode(mode);
        setShowExportImport(true);
    };
    // Number of generic bridge sources shown collapsed under "Other Apps"
    // (rclone is folded into this row now, no longer surfaced separately).
    const otherBridgeAppsCount = GENERIC_BRIDGE_SOURCES.length;
    const backupCellBtn = 'inline-flex items-center justify-center gap-1.5 px-2.5 py-1.5 rounded-lg border border-gray-300 dark:border-gray-600 hover:bg-gray-100 dark:hover:bg-gray-700 text-xs font-medium transition-colors whitespace-nowrap';
    const backupFmtChip = 'px-1.5 py-0.5 rounded bg-gray-100 dark:bg-gray-700/60 text-xs font-mono text-gray-600 dark:text-gray-300';

    const tabs: { id: TabId; label: string; icon: React.ReactNode }[] = [
        {
            id: 'general',
            label: t('settings.general'),
            icon: <Settings size={16} />,
        },
        {
            id: 'connection',
            label: t('settings.connection'),
            icon: <Wifi size={16} />,
        },
        { id: 'aeroshare', label: 'AeroShare', icon: <Share2 size={16} /> },
        { id: 'aerocloud', label: 'AeroCloud', icon: <Cloud size={16} /> },
        {
            id: 'cloudproviders',
            label: t('settings.oauthProviders') || t('settings.cloudProviders'),
            icon: <Cloud size={16} />,
        },
        {
            id: 'transfers',
            label: t('settings.transfers'),
            icon: <Upload size={16} />,
        },
        {
            id: 'filehandling',
            label: t('settings.fileHandling'),
            icon: <FileCheck size={16} />,
        },
        { id: 'ui', label: t('settings.appearance'), icon: <Palette size={16} /> },
        { id: 'security', label: t('settings.security'), icon: <Lock size={16} /> },
        { id: 'backup', label: t('settings.backup'), icon: <Key size={16} /> },
        { id: 'privacy', label: t('settings.privacy'), icon: <Shield size={16} /> },
    ];

    const appearanceTabs: { id: AppearanceSubTabId; label: string; icon: React.ReactNode }[] = [
        {
            id: 'interface',
            label: t('settings.interfaceTab'),
            icon: <Monitor size={13} />,
        },
        {
            id: 'theme',
            label: t('settings.themeTab'),
            icon: <Palette size={13} />,
        },
        {
            id: 'icons',
            label: t('settings.iconsTab'),
            icon: <Shapes size={13} />,
        },
        {
            id: 'backgrounds',
            label: t('settings.backgroundsTab'),
            icon: <Image size={13} />,
        },
    ];

    useEffect(() => {
        if (!isOpen) return;
        const handle = window.setTimeout(() => {
            const activeIndex = Math.max(0, tabs.findIndex((tab) => tab.id === activeTab));
            sidebarButtonRefs.current[activeIndex]?.focus();
        }, 0);
        return () => window.clearTimeout(handle);
    }, [isOpen]); // eslint-disable-line react-hooks/exhaustive-deps

    const focusSidebarTab = useCallback((index: number) => {
        const normalized = (index + tabs.length) % tabs.length;
        const tab = tabs[normalized];
        if (!tab) return;
        setActiveTab(tab.id);
        window.requestAnimationFrame(() => {
            sidebarButtonRefs.current[normalized]?.focus();
        });
    }, [tabs]);

    const handleSidebarKeyDown = useCallback((e: React.KeyboardEvent<HTMLDivElement>) => {
        const currentIndex = Math.max(0, tabs.findIndex((tab) => tab.id === activeTab));

        if (e.key === 'ArrowDown' || e.key === 'ArrowRight') {
            e.preventDefault();
            focusSidebarTab(currentIndex + 1);
        } else if (e.key === 'ArrowUp' || e.key === 'ArrowLeft') {
            e.preventDefault();
            focusSidebarTab(currentIndex - 1);
        } else if (e.key === 'Home') {
            e.preventDefault();
            focusSidebarTab(0);
        } else if (e.key === 'End') {
            e.preventDefault();
            focusSidebarTab(tabs.length - 1);
        } else if (e.key === 'Enter' || e.key === ' ') {
            const focusedIndex = sidebarButtonRefs.current.findIndex((button) => button === document.activeElement);
            if (focusedIndex >= 0) {
                e.preventDefault();
                focusSidebarTab(focusedIndex);
            }
        }
    }, [activeTab, focusSidebarTab, tabs]);

    const handlePanelKeyDown = useCallback((e: React.KeyboardEvent<HTMLDivElement>) => {
        if (e.key === 'Escape') {
            // A modal opened over the panel (TOTP setup) answers ESC itself
            // (Discussion #1527).
            if (isEscapeClaimed()) return;
            e.preventDefault();
            onClose();
            return;
        }

        if (e.key !== 'Tab') return;
        const panel = panelRef.current;
        if (!panel) return;

        const focusable = Array.from(panel.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR))
            .filter((el) => !el.hasAttribute('disabled') && el.offsetParent !== null);
        if (focusable.length === 0) {
            e.preventDefault();
            panel.focus();
            return;
        }

        const first = focusable[0];
        const last = focusable[focusable.length - 1];
        const active = document.activeElement as HTMLElement | null;

        if (e.shiftKey && (!active || active === first || !panel.contains(active))) {
            e.preventDefault();
            last.focus();
        } else if (!e.shiftKey && active === last) {
            e.preventDefault();
            first.focus();
        }
    }, [onClose]);

    const activeTabIndex = Math.max(0, tabs.findIndex((tab) => tab.id === activeTab));
    const activeAppearanceSubTabIndex = Math.max(0, appearanceTabs.findIndex((tab) => tab.id === appearanceSubTab));

    const focusAppearanceSubTab = useCallback((index: number) => {
        const normalized = (index + appearanceTabs.length) % appearanceTabs.length;
        const tab = appearanceTabs[normalized];
        if (!tab) return;
        setAppearanceSubTab(tab.id);
        window.requestAnimationFrame(() => {
            appearanceSubTabRefs.current[normalized]?.focus();
        });
    }, [appearanceTabs]);

    const handleAppearanceSubTabKeyDown = useCallback((e: React.KeyboardEvent<HTMLDivElement>) => {
        const currentIndex = Math.max(0, appearanceTabs.findIndex((tab) => tab.id === appearanceSubTab));

        if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
            e.preventDefault();
            focusAppearanceSubTab(currentIndex + 1);
        } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
            e.preventDefault();
            focusAppearanceSubTab(currentIndex - 1);
        } else if (e.key === 'Home') {
            e.preventDefault();
            focusAppearanceSubTab(0);
        } else if (e.key === 'End') {
            e.preventDefault();
            focusAppearanceSubTab(appearanceTabs.length - 1);
        } else if (e.key === 'Enter' || e.key === ' ') {
            const focusedIndex = appearanceSubTabRefs.current.findIndex((button) => button === document.activeElement);
            if (focusedIndex >= 0) {
                e.preventDefault();
                focusAppearanceSubTab(focusedIndex);
            }
        }
    }, [appearanceSubTab, appearanceTabs, focusAppearanceSubTab]);

    if (!isOpen) return null;

    // An import can fill a provider's stored OAuth app. Without this, a later Save of
    // this panel would write the old value back over it. A field being edited stays.
    const refreshStoredOAuthApps = async () => {
        const providers = ['googledrive', 'dropbox', 'onedrive', 'box', 'pcloud', 'fourshared', 'zohoworkdrive', 'yandexdisk'] as const;
        for (const p of providers) {
            try {
                const loaded = await loadOAuthClientCredentials(p);
                setOauthSettings(previous => ({
                    ...previous,
                    [p]: {
                        clientId: oauthEdits.current[p]?.clientId ? previous[p].clientId : loaded.clientId,
                        clientSecret: oauthEdits.current[p]?.clientSecret ? previous[p].clientSecret : loaded.clientSecret,
                    },
                }));
            } catch (error) {
                logger.warn('OAuth app could not be read after the import', p, error);
            }
        }
    };

    const updateOAuthSetting = (provider: keyof OAuthSettings, field: 'clientId' | 'clientSecret', value: string) => {
        oauthEdits.current[provider] = { ...oauthEdits.current[provider], [field]: true };
        setOauthSettings((prev) => ({
            ...prev,
            [provider]: { ...prev[provider], [field]: value },
        }));
        setHasChanges(true);
    };
    return (
        <>
            <div className="fixed inset-0 z-50 flex items-start justify-center pt-[5vh]">
                {/* Backdrop: intentionally NOT click-to-close — Settings holds unsaved
                    form state, and an accidental outside click used to discard it.
                    Close only via the header X, the footer Cancel, or Escape. */}
                <div className="absolute inset-0 bg-black/50 backdrop-blur-sm" aria-hidden="true" />

                {/* Panel */}
                <div
                    {...modalDrag.panelProps}
                    ref={panelRef}
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="settings-panel-title"
                    data-gui-owned="settings"
                    data-gui-area="general"
                    data-gui-safe={activeTab === 'general' || activeTab === 'ui'}
                    tabIndex={-1}
                    onKeyDown={handlePanelKeyDown}
                    className="relative bg-white dark:bg-gray-800 rounded-lg shadow-2xl w-full max-w-3xl max-h-[85vh] overflow-hidden animate-scale-in flex flex-col"
                >
                    {/* Header: drag moves this modal, not the native app window. */}
                    <div
                        {...modalDrag.dragHandleProps}
                        className="flex items-center justify-between p-4 border-b border-gray-200 dark:border-gray-700 cursor-grab active:cursor-grabbing"
                    >
                        <div className="flex items-center gap-2 pointer-events-none">
                            <Settings size={20} />
                            <h2 id="settings-panel-title" className="text-lg font-semibold">{t('settings.title')}</h2>
                        </div>
                        <button onClick={onClose} aria-label={t('common.close')} className="p-2 hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg transition-colors">
                            <X size={18} />
                        </button>
                    </div>

                    {/* Content */}
                    <div className="flex flex-1 overflow-hidden">
                        {/* Sidebar */}
                        <div
                            role="tablist"
                            aria-orientation="vertical"
                            aria-label={t('settings.title')}
                            onKeyDown={handleSidebarKeyDown}
                            className="w-48 border-r border-gray-200 dark:border-gray-700 p-2 space-y-1"
                        >
                            {tabs.map((tab, index) => (
                                <button
                                    key={tab.id}
                                    data-testid={['security', 'backup', 'cloudproviders'].includes(tab.id) ? undefined : TID.settingsTab}
                                    data-tab={tab.id}
                                    data-agent={['security', 'backup', 'cloudproviders'].includes(tab.id) ? 'deny' : undefined}
                                    ref={(node) => { sidebarButtonRefs.current[index] = node; }}
                                    id={`settings-tab-${tab.id}`}
                                    role="tab"
                                    aria-selected={activeTab === tab.id}
                                    aria-controls={`settings-panel-${tab.id}`}
                                    tabIndex={index === activeTabIndex ? 0 : -1}
                                    onClick={() => setActiveTab(tab.id)}
                                    className={`w-full flex items-start gap-2 px-3 py-2 rounded-lg text-sm transition-colors text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-2 focus-visible:ring-offset-white dark:focus-visible:ring-offset-gray-800 ${activeTab === tab.id ? 'bg-blue-500 text-white' : 'hover:bg-gray-100 dark:hover:bg-gray-700'}`}
                                >
                                    {tab.icon}
                                    {tab.label}
                                </button>
                            ))}
                        </div>

                        {/* Main content */}
                        <div
                            id={`settings-panel-${activeTab}`}
                            role="tabpanel"
                            aria-labelledby={`settings-tab-${activeTab}`}
                            className="flex-1 p-6 overflow-y-auto"
                        >
                            {activeTab === 'general' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.generalSettings')}</h3>

                                    <div className="space-y-4">
                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.defaultLocalPath')}</label>
                                            <div className="flex gap-2">
                                                <input type="text" value={settings.defaultLocalPath} onChange={(e) => updateSetting('defaultLocalPath', e.target.value)} placeholder={t('settings.defaultLocalPathPlaceholder')} className="flex-1 px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-sm" />
                                                <button
                                                    onClick={async () => {
                                                        try {
                                                            const selected = await pickFile({
                                                                directory: true,
                                                                multiple: false,
                                                                title: t('settings.selectDefaultFolder'),
                                                            });
                                                            if (selected && typeof selected === 'string') {
                                                                updateSetting('defaultLocalPath', selected);
                                                            }
                                                        } catch (e) {
                                                            console.error('Folder picker error:', e);
                                                        }
                                                    }}
                                                    className="px-3 py-2 bg-gray-100 dark:bg-gray-700 hover:bg-gray-200 dark:hover:bg-gray-600 rounded-lg transition-colors"
                                                    title={t('common.browse')}
                                                >
                                                    <FolderOpen size={16} />
                                                </button>
                                            </div>
                                        </div>

                                        <div className="flex flex-wrap gap-x-6 gap-y-3">
                                            <Checkbox checked={settings.showHiddenFiles} onChange={(v) => updateSetting('showHiddenFiles', v)} label={<span className="text-sm">{t('settings.showHiddenFiles')}</span>} />

                                            <Checkbox checked={settings.confirmBeforeDelete} onChange={(v) => updateSetting('confirmBeforeDelete', v)} label={<span className="text-sm">{t('settings.confirmBeforeDelete')}</span>} />

                                            <Checkbox checked={settings.showTransferProgress !== false} onChange={(v) => updateSetting('showTransferProgress', v)} label={<span className="text-sm">{t('settings.showTransferProgress')}</span>} />
                                        </div>

                                        <Checkbox
                                            checked={settings.sortFoldersFirst !== false}
                                            onChange={(v) => updateSetting('sortFoldersFirst', v)}
                                            label={
                                                <div>
                                                    <p className="text-sm">{t('settings.sortFoldersFirst')}</p>
                                                    <p className="text-xs text-gray-500">{t('settings.sortFoldersFirstDesc')}</p>
                                                </div>
                                            }
                                        />

                                        <Checkbox
                                            checked={settings.showFileExtensions !== false}
                                            onChange={(v) => updateSetting('showFileExtensions', v)}
                                            label={
                                                <div>
                                                    <p className="text-sm">{t('settings.showFileExtensions')}</p>
                                                    <p className="text-xs text-gray-500">{t('settings.showFileExtensionsDesc')}</p>
                                                </div>
                                            }
                                        />

                                        <Checkbox
                                            checked={settings.rememberLastFolder}
                                            onChange={(v) => updateSetting('rememberLastFolder', v)}
                                            label={
                                                <div>
                                                    <p className="text-sm">{t('settings.rememberLastFolder')}</p>
                                                    <p className="text-xs text-gray-500">{t('settings.rememberLastFolderDesc')}</p>
                                                </div>
                                            }
                                        />

                                        <div className="pt-4 border-t border-gray-200 dark:border-gray-700">
                                            <label className="block text-sm font-medium mb-2">{t('settings.doubleClickAction')}</label>
                                            <div className="flex gap-4">
                                                <label className="flex items-center gap-2 cursor-pointer">
                                                    <input type="radio" name="doubleClickAction" checked={settings.doubleClickAction === 'preview'} onChange={() => updateSetting('doubleClickAction', 'preview')} className="w-4 h-4" />
                                                    <span className="text-sm">{t('settings.doubleClickPreview')}</span>
                                                </label>
                                                <label className="flex items-center gap-2 cursor-pointer">
                                                    <input type="radio" name="doubleClickAction" checked={settings.doubleClickAction === 'download'} onChange={() => updateSetting('doubleClickAction', 'download')} className="w-4 h-4" />
                                                    <span className="text-sm">{t('settings.doubleClickDownload')}</span>
                                                </label>
                                            </div>
                                            <p className="text-xs text-gray-500 mt-1">{t('settings.doubleClickDesc')}</p>
                                        </div>

                                        <div className="pt-4 border-t border-gray-200 dark:border-gray-700">
                                            <label className="block text-sm font-medium mb-2">{t('settings.dateFormat')}</label>
                                            <select value={settings.dateFormat} onChange={(e) => updateSetting('dateFormat', e.target.value as AppSettings['dateFormat'])} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                <option value="localized">{t('settings.dateFormatLocalized')}</option>
                                                <option value="iso">2026-07-08 23:03:05</option>
                                                <option value="dmy">08/07/2026 23:03:05</option>
                                                <option value="mdy">07/08/2026 23:03:05</option>
                                            </select>
                                            <p className="text-xs text-gray-500 mt-1">{t('settings.dateFormatDesc')}</p>
                                        </div>

                                        <div className="pt-4 border-t border-gray-200 dark:border-gray-700">
                                            <h4 className="text-sm font-medium mb-3 flex items-center gap-2">
                                                <Power size={14} />
                                                {t('settings.startupOptions')}
                                            </h4>
                                            <div className="space-y-3">
                                                {portableMode === false && (
                                                    <>
                                                        <Checkbox
                                                            checked={settings.launchOnStartup}
                                                            onChange={(v) => updateSetting('launchOnStartup', v)}
                                                            label={
                                                                <div>
                                                                    <p className="text-sm">{t('settings.launchOnStartup')}</p>
                                                                    <p className="text-xs text-gray-500">{t('settings.launchOnStartupDesc')}</p>
                                                                    {isMsixInstall(installFormat) && (
                                                                        <p className="text-xs text-gray-500">{t('settings.autostartStoreDesc')}</p>
                                                                    )}
                                                                    {autostartHintKey && (
                                                                        <p className="text-xs text-amber-600 dark:text-amber-400">{t(autostartHintKey)}</p>
                                                                    )}
                                                                </div>
                                                            }
                                                        />
                                                        <div className={`pl-6 ${settings.launchOnStartup ? '' : 'opacity-50 pointer-events-none'}`}>
                                                            <Checkbox
                                                                checked={settings.startMinimizedOnAutostart}
                                                                onChange={(v) => updateSetting('startMinimizedOnAutostart', v)}
                                                                label={
                                                                    <div>
                                                                        <p className="text-sm">{t('settings.startMinimizedOnAutostart')}</p>
                                                                        <p className="text-xs text-gray-500">{t('settings.startMinimizedOnAutostartDesc')}</p>
                                                                    </div>
                                                                }
                                                            />
                                                        </div>
                                                    </>
                                                )}
                                                <Checkbox
                                                    checked={settings.closeToTray}
                                                    onChange={(v) => {
                                                        updateSetting('closeToTray', v);
                                                        invoke('set_close_to_tray', { enabled: v }).catch(() => {});
                                                    }}
                                                    label={
                                                        <div>
                                                            <p className="text-sm">{t('settings.closeToTray')}</p>
                                                            <p className="text-xs text-gray-500">{t('settings.closeToTrayDesc')}</p>
                                                        </div>
                                                    }
                                                />
                                            </div>
                                        </div>

                                        <div className="pt-4 border-t border-gray-200 dark:border-gray-700">
                                            <h4 className="text-sm font-medium mb-2">{t('settings.softwareUpdates')}</h4>
                                            <div className="space-y-3">
                                                <CheckUpdateButton onActivityLog={onActivityLog} />
                                                <Checkbox
                                                    checked={settings.disableUpdateChecks}
                                                    onChange={(v) => updateSetting('disableUpdateChecks', v)}
                                                    label={
                                                        <div>
                                                            <p className="text-sm">{t('settings.disableUpdateChecks')}</p>
                                                            <p className="text-xs text-gray-500">{t('settings.disableUpdateChecksDesc')}</p>
                                                        </div>
                                                    }
                                                />
                                            </div>
                                        </div>
                                    </div>
                                </div>
                            )}

                            {activeTab === 'connection' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.connectionSettings')}</h3>

                                    <div className="space-y-4">
                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.connectionTimeout')}</label>
                                            <div className="flex items-center gap-3">
                                                <input type="range" min="10" max="120" value={settings.timeoutSeconds} onChange={(e) => updateSetting('timeoutSeconds', parseInt(e.target.value))} className="flex-1" />
                                                <span className="text-sm w-16 text-right">{settings.timeoutSeconds}s</span>
                                            </div>
                                            <p className="text-xs text-gray-500 mt-1">{t('settings.connectionTimeoutDesc')}</p>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.tlsVersion')}</label>
                                            <select value={settings.tlsVersion} onChange={(e) => updateSetting('tlsVersion', e.target.value as 'auto' | '1.2' | '1.3')} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                <option value="auto">{t('settings.tlsAuto')}</option>
                                                <option value="1.2">{t('settings.tls12')}</option>
                                                <option value="1.3">{t('settings.tls13')}</option>
                                            </select>
                                        </div>

                                        <div className="grid grid-cols-2 gap-4">
                                            <div>
                                                <label className="block text-sm font-medium mb-1">{t('settings.reconnectAttempts')}</label>
                                                <select value={settings.reconnectAttempts} onChange={(e) => updateSetting('reconnectAttempts', parseInt(e.target.value))} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                    {[0, 1, 2, 3, 5, 10].map((n) => (
                                                        <option key={n} value={n}>
                                                            {n === 0 ? t('settings.disabled') : t('settings.attemptsCount', { n })}
                                                        </option>
                                                    ))}
                                                </select>
                                            </div>
                                            <div>
                                                <label className="block text-sm font-medium mb-1">{t('settings.reconnectDelay')}</label>
                                                <select value={settings.reconnectDelay} onChange={(e) => updateSetting('reconnectDelay', parseInt(e.target.value))} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                    {[1, 3, 5, 10, 30].map((n) => (
                                                        <option key={n} value={n}>
                                                            {t('settings.nSeconds', { n })}
                                                        </option>
                                                    ))}
                                                </select>
                                            </div>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-2">{t('settings.ftpMode')}</label>
                                            <div className="flex gap-4">
                                                <label className="flex items-center gap-2 cursor-pointer">
                                                    <input type="radio" name="ftpMode" checked={settings.ftpMode === 'passive'} onChange={() => updateSetting('ftpMode', 'passive')} className="w-4 h-4" />
                                                    <span className="text-sm">{t('settings.ftpPassive')}</span>
                                                </label>
                                                <label className="flex items-center gap-2 cursor-pointer">
                                                    <input type="radio" name="ftpMode" checked={settings.ftpMode === 'active'} onChange={() => updateSetting('ftpMode', 'active')} className="w-4 h-4" />
                                                    <span className="text-sm">{t('settings.ftpActive')}</span>
                                                </label>
                                            </div>
                                            <p className="text-xs text-gray-500 mt-1">{t('settings.ftpModeDesc')}</p>
                                        </div>

                                    </div>
                                </div>
                            )}

                            {activeTab === 'aeroshare' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">AeroShare</h3>

                                    <div className="space-y-4">
                                        {/* AeroShare experimental master flag (P2P-GUI-DESIGN.md
                                            D-GUI-2). Default OFF: hides every AeroShare surface
                                            (friend cards, Add friend, handshake dialog, the Send
                                            dialog) until the §9 release-gating checklist clears. The
                                            Rubrica below stays visible regardless, so contacts can be
                                            managed even when AeroShare is off. */}
                                        <div>
                                            <Checkbox
                                                checked={settings.aeroShareEnabled}
                                                onChange={(v) => updateSetting('aeroShareEnabled', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium flex items-center gap-2">
                                                            <Share2 size={15} className="text-violet-500" />
                                                            {t('aeroShare.experimentalLabel')}
                                                        </p>
                                                        <p className="text-sm text-gray-500">{t('aeroShare.experimentalDesc')}</p>
                                                    </div>
                                                }
                                            />
                                            <p className="text-xs text-amber-600 mt-2 ml-6">{t('aeroShare.experimentalNote')}</p>
                                        </div>

                                        {/* "Send file to user" RECEIVE settings: the Ricezione
                                            toggle + the auto-accept-from-friends opt-in (shown only
                                            when AeroShare is on). The accept opt-in is a sub-option
                                            of receiving. */}
                                        {settings.aeroShareEnabled && (
                                            <div className="ml-6 space-y-3">
                                                <Checkbox
                                                    checked={settings.aeroShareReceiving}
                                                    onChange={(v) => updateSetting('aeroShareReceiving', v)}
                                                    label={
                                                        <div>
                                                            <p className="font-medium flex items-center gap-2">
                                                                <Download size={15} className="text-violet-500" />
                                                                {t('aeroShare.receiveLabel')}
                                                            </p>
                                                            <p className="text-sm text-gray-500">{t('aeroShare.receiveDesc')}</p>
                                                        </div>
                                                    }
                                                />
                                                {settings.aeroShareReceiving && (
                                                    <div className="ml-6 space-y-3">
                                                        <Checkbox
                                                            checked={settings.aeroShareAutoAcceptFriends}
                                                            onChange={(v) => updateSetting('aeroShareAutoAcceptFriends', v)}
                                                            label={
                                                                <div>
                                                                    <p className="font-medium">{t('aeroShare.autoAcceptLabel')}</p>
                                                                    <p className="text-sm text-gray-500">{t('aeroShare.autoAcceptDesc')}</p>
                                                                </div>
                                                            }
                                                        />
                                                        {/* OS notification on receive: the production-critical
                                                            awareness gap - with auto-accept on the receive is
                                                            SILENT, so without this the user does not know a file
                                                            arrived when the window is unfocused. Opt-in, default OFF. */}
                                                        <Checkbox
                                                            checked={settings.aeroShareNotifyOnReceive}
                                                            onChange={(v) => updateSetting('aeroShareNotifyOnReceive', v)}
                                                            label={
                                                                <div>
                                                                    <p className="font-medium flex items-center gap-2">
                                                                        <Bell size={15} className="text-violet-500" />
                                                                        {t('aeroShare.notifyOnReceiveLabel')}
                                                                    </p>
                                                                    <p className="text-sm text-gray-500">{t('aeroShare.notifyOnReceiveDesc')}</p>
                                                                </div>
                                                            }
                                                        />
                                                    </div>
                                                )}
                                            </div>
                                        )}

                                        {/* Privacy & anti-flood (v4.1.0 security follow-ups #370):
                                            friends-only gate, per-sender rate limit, discovery opt-out,
                                            muted senders, and AFID rotation. Source of truth is the
                                            backend peer_settings store (read live by the receive loop),
                                            so this self-contained panel loads/saves via its own commands.
                                            Shown only when AeroShare is on (it governs the P2P inbound). */}
                                        {settings.aeroShareEnabled && (
                                            <div className="border-t border-gray-200 dark:border-gray-700 pt-4 mt-2">
                                                <p className="font-medium flex items-center gap-2 mb-1">
                                                    <ShieldOff size={15} className="text-violet-500" />
                                                    {t('aeroShare.privacy.title')}
                                                </p>
                                                <p className="text-xs text-gray-500 mb-3">{t('aeroShare.privacy.intro')}</p>
                                                <AeroSharePrivacySettings />
                                            </div>
                                        )}

                                        {/* Rubrica (address book): the SAME reusable component as
                                            the AeroShare dialog's Contacts tab (no code duplication),
                                            and ALWAYS shown - contacts remain manageable even when
                                            AeroShare is disabled. */}
                                        <div className="border-t border-gray-200 dark:border-gray-700 pt-4 mt-2">
                                            <p className="font-medium flex items-center gap-2 mb-2">
                                                <Users size={15} className="text-violet-500" />
                                                {t('aeroShare.contacts.title')}
                                            </p>
                                            <AeroShareContacts compact />
                                        </div>
                                    </div>
                                </div>
                            )}

                            {activeTab === 'filehandling' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.fileHandlingTitle')}</h3>

                                    <div className="space-y-4">
                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.whenFileExists')}</label>
                                            <select value={settings.fileExistsAction} onChange={(e) => updateSetting('fileExistsAction', e.target.value as AppSettings['fileExistsAction'])} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                <option value="ask">{t('settings.fileExistsAsk')}</option>
                                                <option value="overwrite">{t('settings.fileExistsOverwrite')}</option>
                                                <option value="skip">{t('settings.fileExistsSkip')}</option>
                                                <option value="rename">{t('settings.fileExistsRename')}</option>
                                                <option value="resume">{t('settings.fileExistsResume')}</option>
                                                <option disabled>── {t('settings.smartSync')} ──</option>
                                                <option value="overwrite_if_newer">{t('settings.overwriteIfNewer')}</option>
                                                <option value="overwrite_if_different">{t('settings.overwriteIfDifferent')}</option>
                                                <option value="skip_if_identical">{t('settings.skipIfIdentical')}</option>
                                            </select>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.transferModeLabel')}</label>
                                            <select value={settings.transferMode} onChange={(e) => updateSetting('transferMode', e.target.value as 'auto' | 'ascii' | 'binary')} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                <option value="auto">{t('settings.transferModeAuto')}</option>
                                                <option value="binary">{t('settings.transferModeBinary')}</option>
                                                <option value="ascii">{t('settings.transferModeAscii')}</option>
                                            </select>
                                            <p className="text-xs text-gray-500 mt-1">{t('settings.transferModeDesc')}</p>
                                        </div>

                                        <Checkbox
                                            checked={settings.preserveTimestamps}
                                            onChange={(v) => updateSetting('preserveTimestamps', v)}
                                            label={
                                                <div>
                                                    <p className="font-medium">{t('settings.preserveTimestampsLabel')}</p>
                                                    <p className="text-sm text-gray-500">{t('settings.preserveTimestampsDesc')}</p>
                                                </div>
                                            }
                                        />
                                    </div>

                                    {/* Deliverable G #3: in-app File associations (compact, OS-backed) */}
                                    <div className="pt-4 border-t border-gray-200 dark:border-gray-700">
                                        <FileAssociationsPanel compact />
                                    </div>
                                </div>
                            )}

                            {activeTab === 'transfers' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.transferSettings')}</h3>

                                    <div className="space-y-4">
                                        {/* TQ-4: Transfer Queue staging gate. Default ON = legacy
                                            immediate-transfer flow (byte-identical to today, the
                                            regression oracle for the Transfer Queue rollout).
                                            Toggle OFF parks transfers in the queue panel as
                                            staged so the user can prune before pressing Start. */}
                                        <div>
                                            <label className="flex items-start gap-2 cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={settings.autoStartTransfers}
                                                    onChange={(e) => updateSetting('autoStartTransfers', e.target.checked)}
                                                    className="mt-1 w-4 h-4 rounded text-amber-500 focus:ring-amber-500"
                                                />
                                                <span className="flex-1">
                                                    <span className="block text-sm font-medium text-gray-700 dark:text-gray-200">
                                                        {t('settings.autoStartTransfers')}
                                                    </span>
                                                    <span className="block text-xs text-gray-500 dark:text-gray-400 mt-0.5">
                                                        {t('settings.autoStartTransfersHelp')}
                                                    </span>
                                                </span>
                                            </label>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.concurrentTransfers')}</label>
                                            <select value={settings.maxConcurrentTransfers} onChange={(e) => updateSetting('maxConcurrentTransfers', parseInt(e.target.value))} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                {[1, 2, 3, 4, 5, 6, 8].map((n) => (
                                                    <option key={n} value={n}>
                                                        {n === 1 ? t('settings.oneFileAtATime') : t('settings.nFilesAtATime', { n })}
                                                    </option>
                                                ))}
                                            </select>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.downloadSegments')}</label>
                                            <select value={settings.downloadSegments} onChange={(e) => updateSetting('downloadSegments', parseInt(e.target.value))} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                {[0, 2, 4, 8, 16].map((n) => (
                                                    <option key={n} value={n}>
                                                        {n === 0 ? t('settings.downloadSegmentsAuto') : t('settings.downloadSegmentsN', { n })}
                                                    </option>
                                                ))}
                                            </select>
                                            <p className="text-xs text-gray-500 mt-1">{t('settings.downloadSegmentsDesc')}</p>
                                        </div>

                                        <div>
                                            <label className="flex items-start gap-2 cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={settings.verifyDownloadHash}
                                                    onChange={(e) => updateSetting('verifyDownloadHash', e.target.checked)}
                                                    className="mt-1 w-4 h-4 rounded text-amber-500 focus:ring-amber-500"
                                                />
                                                <span className="flex-1">
                                                    <span className="block text-sm font-medium text-gray-700 dark:text-gray-200">
                                                        {t('settings.verifyDownloadHash')}
                                                    </span>
                                                    <span className="block text-xs text-gray-500 dark:text-gray-400 mt-0.5">
                                                        {t('settings.verifyDownloadHashHelp')}
                                                    </span>
                                                </span>
                                            </label>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.retryCountOnError')}</label>
                                            <select value={settings.retryCount} onChange={(e) => updateSetting('retryCount', parseInt(e.target.value))} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                {[0, 1, 2, 3, 5].map((n) => (
                                                    <option key={n} value={n}>
                                                        {n === 0 ? t('settings.noRetries') : t('settings.retriesCount', { n })}
                                                    </option>
                                                ))}
                                            </select>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1">{t('settings.connectionTimeout')}</label>
                                            <select value={settings.timeoutSeconds} onChange={(e) => updateSetting('timeoutSeconds', parseInt(e.target.value))} className="w-full px-3 py-2 border border-gray-300 dark:border-gray-600 rounded-lg bg-white dark:bg-gray-700 text-gray-900 dark:text-gray-100 text-sm">
                                                {[10, 30, 60, 120].map((n) => (
                                                    <option key={n} value={n}>
                                                        {t('settings.nSeconds', { n })}
                                                    </option>
                                                ))}
                                            </select>
                                        </div>

                                        {nativeRsyncCompiled && (
                                            <div className="border-t border-gray-200 dark:border-gray-700 pt-4 mt-4">
                                                <h4 className="font-medium">{t('settings.nativeRsync.title')}</h4>
                                                <p className="text-sm text-gray-500 mt-1">{t('settings.nativeRsync.description')}</p>
                                                <div className="mt-3 grid grid-cols-3 gap-1 rounded-lg border border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-800 p-1 max-w-md">
                                                    {[
                                                        { value: 'auto', label: t('settings.nativeRsync.modeAuto') },
                                                        { value: 'classic', label: t('settings.nativeRsync.modeClassic') },
                                                        { value: 'native', label: t('settings.nativeRsync.modeNative') },
                                                    ].map((option) => {
                                                        const isClassic = option.value === 'classic';
                                                        const isDisabled = isClassic && !classicRsyncAvailable;
                                                        const tooltip = isDisabled
                                                            ? t('settings.nativeRsync.classicNotFoundTooltip')
                                                            : isClassic && classicRsyncPath
                                                                ? t('settings.nativeRsync.classicAt', { path: classicRsyncPath })
                                                                : undefined;
                                                        return (
                                                            <button
                                                                key={option.value}
                                                                type="button"
                                                                disabled={isDisabled}
                                                                title={tooltip}
                                                                className={`px-3 py-1.5 rounded-md text-xs font-medium transition-colors ${
                                                                    isDisabled
                                                                        ? 'opacity-40 cursor-not-allowed text-gray-400 dark:text-gray-500'
                                                                        : nativeRsyncMode === option.value
                                                                            ? 'bg-white dark:bg-gray-700 text-blue-600 dark:text-blue-300 shadow-sm'
                                                                            : 'text-gray-500 dark:text-gray-400 hover:text-gray-700 dark:hover:text-gray-200'
                                                                }`}
                                                                onClick={async () => {
                                                                    if (isDisabled) return;
                                                                    try {
                                                                        await invoke('native_rsync_mode_set', {
                                                                            mode: option.value,
                                                                        });
                                                                        setNativeRsyncMode(option.value as 'auto' | 'classic' | 'native');
                                                                        flashSaved();
                                                                    } catch (error) {
                                                                        logger.error('Failed to update native rsync setting:', error);
                                                                    }
                                                                }}
                                                            >
                                                                {option.label}
                                                            </button>
                                                        );
                                                    })}
                                                </div>
                                                {!classicRsyncAvailable && (
                                                    <p className="text-xs text-gray-500 dark:text-gray-400 mt-2">
                                                        {t('settings.nativeRsync.classicNotDetected')}
                                                    </p>
                                                )}
                                                <p className="text-xs text-amber-600 mt-2">{t('settings.nativeRsync.experimental')}</p>
                                            </div>
                                        )}
                                    </div>

                                    {/* The resume store is capped, and forgetting a destination is
                                        the documented escape from that cap. It reached only the CLI
                                        until now, so a GUI user could watch the cap drop their
                                        oldest resumable transfer with nothing to clear instead. */}
                                    <CheckpointEndpoints />
                                </div>
                            )}

                            {activeTab === 'aerocloud' && <SettingsAeroCloudTab onClose={onClose} onOpenCloudPanel={onOpenCloudPanel} />}

                            {activeTab === 'cloudproviders' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.cloudProviderSettings')}</h3>
                                    <div className="flex items-center justify-between">
                                        <p className="text-sm text-gray-500">{t('settings.cloudProviderDesc')}</p>
                                        <button data-agent="deny" type="button" onClick={() => setShowOAuthSecrets(!showOAuthSecrets)} className="flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-200 border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors flex-shrink-0">
                                            {showOAuthSecrets ? <EyeOff size={14} /> : <Eye size={14} />}
                                            {showOAuthSecrets ? t('settings.hideSecrets') : t('settings.showSecrets')}
                                        </button>
                                    </div>

                                    {/* AeroCloud moved to its own tab: see SettingsAeroCloudTab */}

                                    {/* Google API (Drive + Photos) */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.googledrive ? <PROVIDER_LOGOS.googledrive size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">Google API</h4>
                                                    <p className="text-xs text-gray-500">Google Drive, Google Photos</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://console.cloud.google.com/apis/credentials')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientId')}</label>
                                                <input type="text" value={oauthSettings.googledrive.clientId} onChange={(e) => updateOAuthSetting('googledrive', 'clientId', e.target.value)} placeholder={t('settings.googleClientIdPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.googledrive.clientSecret} onChange={(e) => updateOAuthSetting('googledrive', 'clientSecret', e.target.value)} placeholder={t('settings.googleClientSecretPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* Dropbox */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.dropbox ? <PROVIDER_LOGOS.dropbox size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">Dropbox</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.connectWithDropbox')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://www.dropbox.com/developers/apps')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.appKey')}</label>
                                                <input type="text" value={oauthSettings.dropbox.clientId} onChange={(e) => updateOAuthSetting('dropbox', 'clientId', e.target.value)} placeholder={t('settings.dropboxClientIdPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.appSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.dropbox.clientSecret} onChange={(e) => updateOAuthSetting('dropbox', 'clientSecret', e.target.value)} placeholder={t('settings.dropboxClientSecretPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* OneDrive */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.onedrive ? <PROVIDER_LOGOS.onedrive size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">OneDrive</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.connectWithMicrosoft')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://portal.azure.com/#blade/Microsoft_AAD_RegisteredApps')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.applicationId')}</label>
                                                <input type="text" value={oauthSettings.onedrive.clientId} onChange={(e) => updateOAuthSetting('onedrive', 'clientId', e.target.value)} placeholder={t('settings.onedriveClientIdPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.onedrive.clientSecret} onChange={(e) => updateOAuthSetting('onedrive', 'clientSecret', e.target.value)} placeholder={t('settings.onedriveClientSecretPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* Box */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.box ? <PROVIDER_LOGOS.box size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">Box</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.connectWithBox')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://app.box.com/developers/console')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientId')}</label>
                                                <input type="text" value={oauthSettings.box.clientId} onChange={(e) => updateOAuthSetting('box', 'clientId', e.target.value)} placeholder={t('settings.boxClientIdPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.box.clientSecret} onChange={(e) => updateOAuthSetting('box', 'clientSecret', e.target.value)} placeholder={t('settings.boxClientSecretPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* pCloud */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.pcloud ? <PROVIDER_LOGOS.pcloud size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">pCloud Drive</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.connectWithPcloud')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://docs.pcloud.com/my_apps/')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.manageCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientId')}</label>
                                                <input type="text" value={oauthSettings.pcloud.clientId} onChange={(e) => updateOAuthSetting('pcloud', 'clientId', e.target.value)} placeholder={t('settings.pcloudClientIdPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.pcloud.clientSecret} onChange={(e) => updateOAuthSetting('pcloud', 'clientSecret', e.target.value)} placeholder={t('settings.pcloudClientSecretPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* 4shared (OAuth 1.0) */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.fourshared ? <PROVIDER_LOGOS.fourshared size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">4shared</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.foursharedDesc')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://www.4shared.com/developer/docs/app/')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.consumerKey')}</label>
                                                <input type="text" value={oauthSettings.fourshared.clientId} onChange={(e) => updateOAuthSetting('fourshared', 'clientId', e.target.value)} placeholder={t('settings.foursharedClientIdPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.consumerSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.fourshared.clientSecret} onChange={(e) => updateOAuthSetting('fourshared', 'clientSecret', e.target.value)} placeholder={t('settings.foursharedClientSecretPlaceholder')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* Zoho WorkDrive */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.zohoworkdrive ? <PROVIDER_LOGOS.zohoworkdrive size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">Zoho WorkDrive</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.zohoWorkDriveDesc')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://api-console.zoho.com/')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientId')}</label>
                                                <input type="text" value={oauthSettings.zohoworkdrive.clientId} onChange={(e) => updateOAuthSetting('zohoworkdrive', 'clientId', e.target.value)} placeholder="1000.XXXXXXXXXXXXXXXXXXXX" className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.zohoworkdrive.clientSecret} onChange={(e) => updateOAuthSetting('zohoworkdrive', 'clientSecret', e.target.value)} placeholder="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* Yandex Disk */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.yandexdisk ? <PROVIDER_LOGOS.yandexdisk size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">Yandex Disk</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.yandexDiskDesc')}</p>
                                                </div>
                                            </div>
                                            <button onClick={() => openUrl('https://oauth.yandex.com/client/new')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                                                {t('settings.getCredentials')} <ExternalLink size={12} />
                                            </button>
                                        </div>
                                        <div className="grid grid-cols-2 gap-3">
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientId')}</label>
                                                <input type="text" value={oauthSettings.yandexdisk.clientId} onChange={(e) => updateOAuthSetting('yandexdisk', 'clientId', e.target.value)} placeholder="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                            <div>
                                                <label className="block text-xs font-medium mb-1">{t('settings.clientSecret')}</label>
                                                <input type={showOAuthSecrets ? 'text' : 'password'} value={oauthSettings.yandexdisk.clientSecret} onChange={(e) => updateOAuthSetting('yandexdisk', 'clientSecret', e.target.value)} placeholder="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                                            </div>
                                        </div>
                                    </div>

                                    {/* GitHub: Device Flow OAuth */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3">
                                        <div className="flex items-center justify-between">
                                            <div className="flex items-center gap-2">
                                                <div className="w-8 h-8 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">{PROVIDER_LOGOS.github ? <PROVIDER_LOGOS.github size={18} /> : <Cloud size={16} />}</div>
                                                <div>
                                                    <h4 className="font-medium">GitHub</h4>
                                                    <p className="text-xs text-gray-500">{t('settings.githubOauthDesc') || 'Device Flow OAuth: no Client ID needed'}</p>
                                                </div>
                                            </div>
                                            <span className="text-xs bg-green-100 dark:bg-green-800 text-green-700 dark:text-green-300 px-2 py-0.5 rounded-full">{t('settings.noApiKeysNeeded') || 'No API keys needed'}</span>
                                        </div>
                                        <p className="text-sm text-gray-600 dark:text-gray-400">{t('settings.githubOauthInfo') || 'GitHub uses Device Flow OAuth with the built-in AeroFTP App. No client credentials are required. You can also use a Personal Access Token or a GitHub App .pem key from the connection screen.'}</p>
                                    </div>

                                    <div className="p-3 bg-blue-50 dark:bg-blue-900/30 rounded-lg border border-blue-200 dark:border-blue-700 flex items-start gap-2">
                                        <Shield size={16} className="mt-0.5 flex-shrink-0 text-blue-500 dark:text-blue-400" />
                                        <p className="text-sm text-blue-700 dark:text-blue-300">{t('settings.oauthNote')}</p>
                                    </div>
                                </div>
                            )}

                            {activeTab === 'ui' && (
                                <div className="space-y-4">
                                    {/* Appearance Sub-tabs */}
                                    <div
                                        role="tablist"
                                        aria-orientation="horizontal"
                                        aria-label={t('settings.appearance')}
                                        onKeyDown={handleAppearanceSubTabKeyDown}
                                        className="flex gap-1 border-b border-gray-200 dark:border-gray-700"
                                    >
                                        {appearanceTabs.map((sub, index) => (
                                            <button
                                                key={sub.id}
                                                ref={(node) => { appearanceSubTabRefs.current[index] = node; }}
                                                id={`settings-appearance-tab-${sub.id}`}
                                                role="tab"
                                                aria-selected={appearanceSubTab === sub.id}
                                                aria-controls={`settings-appearance-panel-${sub.id}`}
                                                tabIndex={index === activeAppearanceSubTabIndex ? 0 : -1}
                                                onClick={() => setAppearanceSubTab(sub.id)}
                                                className={`flex items-center gap-1.5 px-3 py-2 text-xs font-medium rounded-t-lg transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-2 focus-visible:ring-offset-white dark:focus-visible:ring-offset-gray-800 ${appearanceSubTab === sub.id ? 'bg-blue-500/10 text-blue-600 dark:text-blue-400 border-b-2 border-blue-500' : 'text-gray-500 hover:text-gray-700 dark:hover:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700/50'}`}
                                            >
                                                {sub.icon}
                                                {sub.label}
                                            </button>
                                        ))}
                                    </div>

                                    {/* Sub-tab: Theme */}
                                    {appearanceSubTab === 'theme' && (
                                        <div id="settings-appearance-panel-theme" role="tabpanel" aria-labelledby="settings-appearance-tab-theme" className="space-y-4">
                                            <AppearanceModeControls />
                                            <p className="text-xs text-gray-500">{t('settings.themeDesc')}</p>
                                            <div className="grid grid-cols-2 gap-3">
                                                {[
                                                    {
                                                        id: 'light' as Theme,
                                                        label: t('settings.themeLightLabel'),
                                                        icon: <Sun size={20} />,
                                                        colors: ['#ffffff', '#f3f4f6', '#3b82f6'],
                                                        selectedBorder: 'border-blue-500 ring-1 ring-blue-500/30 bg-blue-500/5',
                                                        selectedIcon: 'text-blue-500',
                                                        checkBg: 'bg-blue-500',
                                                        desc: t('settings.themeLightDesc'),
                                                    },
                                                    {
                                                        id: 'dark' as Theme,
                                                        label: t('settings.themeDarkLabel'),
                                                        icon: <Moon size={20} />,
                                                        colors: ['#111827', '#1f2937', '#3b82f6'],
                                                        selectedBorder: 'border-blue-500 ring-1 ring-blue-500/30 bg-blue-500/5',
                                                        selectedIcon: 'text-blue-500',
                                                        checkBg: 'bg-blue-500',
                                                        desc: t('settings.themeDarkDesc'),
                                                    },
                                                    {
                                                        id: 'truedark' as Theme,
                                                        label: t('settings.themeTruedarkLabel'),
                                                        icon: <MoonStar size={20} />,
                                                        colors: ['#010409', '#0d1117', '#30363d'],
                                                        selectedBorder: 'border-zinc-400 ring-1 ring-zinc-400/30 bg-zinc-400/5',
                                                        selectedIcon: 'text-zinc-300',
                                                        checkBg: 'bg-zinc-500',
                                                        desc: t('settings.themeTruedarkDesc'),
                                                    },
                                                    {
                                                        id: 'tokyo' as Theme,
                                                        label: t('settings.themeTokyoLabel'),
                                                        icon: (
                                                            <svg viewBox="0 0 32 32" width={20} height={20} fill="currentColor">
                                                                <path d="M30.43,12.124c-0.441-1.356-1.289-2.518-2.454-3.358c-1.157-0.835-2.514-1.276-3.924-1.276c-0.44,0.001-0.898,0.055-1.368,0.158c-0.048-0.492-0.145-0.96-0.288-1.395c-0.442-1.345-1.287-2.498-2.442-3.335c-1.111-0.805-2.44-1.212-3.776-1.242C16.054,1.64,16,1.64,16,1.64s-0.105,0.014-0.151,0.036c-1.336,0.029-2.664,0.437-3.776,1.241c-1.155,0.837-2,1.991-2.442,3.335C9.488,6.686,9.392,7.154,9.343,7.648C8.859,7.542,8.415,7.462,7.926,7.491C6.511,7.496,5.153,7.942,4,8.783c-1.151,0.839-1.99,1.994-2.428,3.34s-0.437,2.774,0.001,4.129c0.439,1.358,1.275,2.518,2.417,3.353c0.369,0.271,0.785,0.507,1.239,0.706c-0.251,0.428-0.448,0.863-0.588,1.298c-0.432,1.349-0.427,2.778,0.016,4.135c0.443,1.354,1.282,2.51,2.427,3.341c1.145,0.832,2.503,1.272,3.927,1.275c1.422,0,2.78-0.437,3.926-1.263c0.371-0.268,0.724-0.589,1.053-0.96c0.319,0.36,0.659,0.673,1.013,0.932c1.145,0.839,2.509,1.285,3.946,1.291c1.428,0,2.789-0.441,3.938-1.275c1.153-0.838,1.995-2.004,2.435-3.37c0.439-1.368,0.438-2.804-0.007-4.152c-0.137-0.417-0.329-0.837-0.573-1.251c0.44-0.192,0.842-0.418,1.199-0.675c1.151-0.831,1.998-1.991,2.446-3.355C30.865,14.918,30.869,13.48,30.43,12.124z" />
                                                            </svg>
                                                        ),
                                                        colors: ['#1a1b26', '#16161e', '#9d7cd8'],
                                                        selectedBorder: 'border-purple-500 ring-1 ring-purple-500/30 bg-purple-500/5',
                                                        selectedIcon: 'text-purple-500',
                                                        checkBg: 'bg-purple-500',
                                                        desc: t('settings.themeTokyoDesc'),
                                                    },
                                                    {
                                                        id: 'cyber' as Theme,
                                                        label: t('settings.themeCyberLabel'),
                                                        icon: (
                                                            <svg viewBox="0 0 100 100" width={20} height={20} fill="currentColor">
                                                                <path d="M73.142 41.007c0-.084.003-.166.003-.25 0-14.843-6.384-26.875-14.259-26.875-2.438 0-4.733 1.156-6.739 3.191a2.997 2.997 0 01-4.294 0c-2.007-2.035-4.301-3.191-6.739-3.191-7.875 0-14.26 12.032-14.26 26.875 0 .084.003.166.003.25C15.209 44.052 7.5 49.325 7.5 55.324 7.5 64.752 26.528 69.8 50 69.8s42.5-5.047 42.5-14.476c0-5.999-7.709-11.272-19.358-14.317z" />
                                                                <path d="M76.908 69.209c-17.939 3.926-35.878 3.926-53.817 0-1.505 0-2.611 1.508-2.249 3.068l2.776 10.722c.256 1.104 1.184 1.88 2.249 1.88l12.475 1.185c.665.063 1.337.083 1.999-.011 2.005-.285 3.887-1.279 5.227-2.917 1.309-1.601 2.82-2.517 4.431-2.517s3.122.916 4.431 2.517c1.34 1.639 3.222 2.632 5.227 2.917.662.094 1.334.075 1.999.011l12.475-1.185c1.065 0 1.994-.776 2.249-1.88l2.776-10.722c.363-1.56-.742-3.068-2.248-3.068zM42.99 79.172c-.299 2.048-3.989 3.134-8.243 2.427-4.254-.707-7.461-2.94-7.162-4.988.299-2.048 3.989-3.135 8.243-2.427s7.461 2.94 7.162 4.988zm22.263 2.427c-4.254.707-7.945-.38-8.243-2.427-.299-2.048 2.908-4.281 7.162-4.988s7.945.38 8.243 2.427c.298 2.048-2.908 4.281-7.162 4.988z" />
                                                            </svg>
                                                        ),
                                                        colors: ['#0a0e17', '#0d1117', '#10b981'],
                                                        selectedBorder: 'border-emerald-500 ring-1 ring-emerald-500/30 bg-emerald-500/5',
                                                        selectedIcon: 'text-emerald-500',
                                                        checkBg: 'bg-emerald-500',
                                                        desc: t('settings.themeCyberDesc'),
                                                    },
                                                    {
                                                        id: 'green' as Theme,
                                                        label: t('settings.themeGreenLabel'),
                                                        icon: <Leaf size={20} />,
                                                        colors: ['#0f1f17', '#081410', '#22c55e'],
                                                        selectedBorder: 'border-green-500 ring-1 ring-green-500/30 bg-green-500/5',
                                                        selectedIcon: 'text-green-500',
                                                        checkBg: 'bg-green-500',
                                                        desc: t('settings.themeGreenDesc'),
                                                    },
                                                    {
                                                        id: 'ice' as Theme,
                                                        label: t('settings.themeIceLabel'),
                                                        icon: <Snowflake size={20} />,
                                                        colors: ['#f4f9ff', '#e8f2fc', '#0ea5e9'],
                                                        selectedBorder: 'border-sky-500 ring-1 ring-sky-500/30 bg-sky-500/5',
                                                        selectedIcon: 'text-sky-500',
                                                        checkBg: 'bg-sky-500',
                                                        desc: t('settings.themeIceDesc'),
                                                    },
                                                    {
                                                        id: 'redhorse' as Theme,
                                                        label: t('settings.themeRedlavaLabel'),
                                                        icon: (
                                                            <svg viewBox="0 0 595.276 595.276" width={20} height={20} fill="currentColor">
                                                                <g transform="translate(-94.792221,-3.5161713)">
                                                                    <path d="m 600.556,344.384 c -1.567,-5.375 -5.729,-22.602 -6.758,-29.078 -0.669,-4.206 -2.632,-9.62 -5.049,-15.131 1.989,-0.37 3.875,-0.798 5.538,-1.291 9.383,-2.784 22.537,-3.939 31.137,-7.776 4.973,-2.219 8.814,-2.828 10.934,-1.925 2.267,0.965 2.776,2.796 5.983,5.56 1.979,1.705 -0.237,4.346 -0.448,9.872 -0.21,5.526 -3.263,16.812 -5.637,22.78 -2.374,5.969 -2.531,7.585 -5.607,10.712 -3.077,3.127 -3.156,7.377 -3.654,10.897 -0.452,3.198 -2.294,5.001 -4.146,7.268 -1.851,2.267 -3.543,5.238 -7.168,6.069 -2.982,0.683 -4.664,1.047 -8.235,0.864 -0.403,-0.021 -0.812,-0.065 -1.227,-0.122 -2.25,-6.031 -4.415,-14.417 -5.663,-18.699 z M 144.823,444.673 c -4.475,2.462 -16.559,10.965 -20.14,15.217 8.056,-5.371 16.112,-7.832 26.853,-7.832 10.741,0 24.839,-1.119 29.315,-16.336 -0.447,5.818 -4.923,14.993 -8.504,19.021 3.804,-0.671 9.399,-6.042 12.755,-10.518 3.357,-4.475 11.86,-15.44 18.126,-17.902 -3.133,2.685 -6.042,8.951 -7.832,12.755 -1.79,3.804 -5.371,8.727 -9.175,12.755 4.923,-2.014 9.846,-8.503 13.203,-11.86 3.357,-3.357 16.336,-10.741 21.93,-15.217 -2.685,5.595 -15.217,19.245 -22.74,24.258 17.902,-2.685 41.761,-28.957 49.146,-53.349 -1.343,14.769 -9.175,33.343 -14.322,40.727 16.559,-13.65 26.406,-43.86 28.196,-54.154 1.79,9.846 -4.923,28.867 -11.999,40.818 16.112,-14.322 22.378,-42.965 24.168,-54.602 1.732,-11.258 8.159,-26.017 26.079,-34.382 -0.203,1.854 -0.36,3.689 -0.445,5.468 -0.597,12.532 0.586,30.344 7.076,44.889 6.123,13.724 12.033,26.677 10.231,33.887 -2.626,10.505 -5.909,18.383 -9.192,26.262 -3.283,7.878 -1.313,13.131 4.596,18.383 5.909,5.252 19.576,22.107 26.141,29.329 6.566,7.222 19.693,22.154 25.063,33.119 2.647,5.404 7.385,10.741 8.727,16.783 1.493,6.717 5.072,6.645 8.239,9.812 3.166,3.167 1.475,5.414 1.909,10.5 0.314,3.689 2.853,5.304 6.55,6.228 3.697,0.924 10.845,1.396 16.73,0.941 5.152,-0.398 11.615,-2.801 10.754,-6.844 -0.917,-4.309 -2.812,-8.707 -5.214,-11.841 -2.499,-3.259 -4.172,-5.391 -8.794,-8.164 -4.622,-2.773 -5.048,-5.597 -8.215,-8.764 -3.167,-3.167 -10.666,-14.379 -15.918,-20.288 -5.252,-5.909 -20.035,-32.178 -25.287,-40.056 -5.252,-7.878 -7.087,-13.784 -3.804,-19.692 1.911,-3.44 4.966,-8.396 9.282,-13.46 7.819,3.508 13.088,5.396 18.262,7.983 7.879,3.939 24.771,6.716 35.363,13.728 10.949,7.248 20.289,10.294 24.765,15.068 2.336,2.492 5.967,3.58 8.802,3.431 2.772,-0.146 4.637,-0.163 5.677,2.437 1.04,2.6 3.07,4.884 2.184,7.988 -0.887,3.104 -2.217,5.321 0,9.312 2.217,3.991 7.538,9.756 11.973,12.416 4.435,2.661 5.321,4.434 7.095,0.444 1.774,-3.991 3.991,-11.53 5.321,-16.407 1.33,-4.878 -0.887,-10.642 -2.217,-14.19 -1.33,-3.548 -5.712,-4.172 -7.132,-8.116 -1.007,-2.797 -3.218,-5.265 -5.818,-6.825 -2.6,-1.56 -14.678,-5.45 -26.331,-11.375 -13.203,-6.713 -23.47,-13.767 -30.732,-17.156 -10.07,-4.699 -11.875,-7.323 -12.531,-14.546 -0.208,-2.283 0.677,-6.751 1.672,-11.562 0.508,-2.456 0.925,-4.864 1.161,-7.631 7.797,-8.295 16.092,-21.235 18.083,-32.848 6.968,-2.323 10.87,-5.003 16.59,-6.719 15.665,-4.699 38.455,-8.763 52.922,-9.208 21.567,-0.664 38.188,-3.978 49.935,-12.111 7.835,-5.424 13.77,-10.452 20.401,-18.148 0.838,2.218 2.317,4.67 3.423,6.847 2.617,5.155 10.412,16.495 14.937,22.896 4.524,6.401 11.595,23.895 14.969,29.001 3.375,5.106 2.84,10.922 1.742,15.102 -1.098,4.179 -10.621,21.535 -12.281,24.077 -1.661,2.542 -4.935,3.668 -6.839,7.139 -1.905,3.471 -3.116,5.76 -5.246,6.197 -2.102,0.431 -3.194,1.866 -3.94,3.359 -0.859,1.718 -3.663,3.45 -6.693,3.647 -3.03,0.197 -4.883,-0.965 -6.04,-3.149 -0.746,-1.41 -1.339,-3.131 -4.147,-4.977 -2.903,-1.908 -4.336,-3.415 -7.631,-3.982 -4.084,-0.702 -6.38,0.291 -10.729,3.617 -4.348,3.326 -8.941,7.58 -10.796,11.809 -1.855,4.229 -1.806,4.986 0.614,7.111 2.42,2.125 3.398,3.127 6.013,3.565 2.615,0.439 5.645,0.242 8.896,1.096 3.251,0.854 7.357,3.174 10.559,3.27 3.201,0.096 7.819,-1.421 13.781,-3.33 5.962,-1.909 10.728,-1.153 14.98,-1.278 4.252,-0.124 8.65,-2.692 10.041,-7.043 1.391,-4.351 6.103,-13.786 8.251,-18.186 2.148,-4.4 12.577,-19.532 15.532,-23.223 2.955,-3.691 6.131,-6.332 7.278,-9.754 1.058,-3.157 1.697,-8.102 2.13,-13.831 1.513,-1.356 3.177,-2.576 4.845,-3.801 3.337,-2.449 10.069,-5.47 15.508,-11.602 3.763,-4.243 7.068,-7.282 10.955,-9.249 4.487,-2.271 6.036,-8.021 6.346,-11.354 0.423,-4.544 2.223,-8.326 3.867,-15.181 1.644,-6.855 3.342,-17.62 4.281,-22.259 0.94,-4.639 3.965,-8.913 6.051,-13.605 2.087,-4.692 2.636,-10.348 0.186,-13.685 -2.449,-3.337 -4.848,-4.696 -6.958,-8.164 -2.11,-3.467 -6.149,-6.628 -9.573,-6.533 -4.375,0.121 -9.142,-0.278 -14.178,-1.1 -4.194,-0.684 -30.018,-5.595 -37.89,-6.848 0.759,-18.582 -5.553,-34.42 -15.029,-44.676 -7.479,-8.095 -14.323,-17.697 -15.075,-30.728 -0.815,-14.13 -5.851,-34.397 -6.125,-43.639 -0.274,-9.242 2.436,-24.14 6.661,-28.188 6.747,4.267 21.667,8.191 30.619,6.585 6.971,-1.251 15.941,2.381 19.527,2.962 3.586,0.58 3.974,1.933 6.739,5.159 2.765,3.225 4.345,5.069 9.14,4.357 4.795,-0.712 9.21,-3.669 9.21,-3.669 0,0 0.821,-2.645 -0.744,-6.272 5.349,0.256 8.186,-0.153 8.823,-5.021 0.512,-3.916 0.312,-5.314 -2.316,-9.007 -1.796,-2.524 -0.067,-5.52 -1.251,-8.056 -1.588,-3.4 -4.62,-5.098 -8.996,-6.6 -4.376,-1.502 -15.507,-6.38 -21.44,-12.4 -5.933,-6.021 -13.454,-12.993 -15.824,-15.758 -2.37,-2.765 -6.087,-2.186 -10.689,-9.767 -3.619,-5.961 -8.071,-7.742 -13.655,-7.952 -4.154,-3.129 -6.307,-13.316 -11.53,-17.668 -0.581,-0.484 -1.503,-0.478 -1.811,0.304 -2.005,5.088 -2.668,10.147 -0.044,14.49 -4.379,-2.625 -12.139,-7.409 -16.33,-11.034 -0.582,-0.504 -1.101,-0.359 -1.267,0.429 -1.317,6.254 2.159,11.326 4.935,15.055 -11.862,-3.401 -26.696,1.575 -33.848,6.982 -11.254,8.506 -15.985,15.782 -25.135,17.376 4.356,0.895 11.24,-0.484 13.61,-1.145 -3.07,2.18 -13.302,5.015 -17.128,6.562 -6.332,2.561 -11.698,6.483 -18.301,13.864 7.743,-5.455 12.526,-8.088 17.037,-9.822 3.651,-1.404 7.212,-2.138 16.201,-4.441 -10.867,3.935 -17.815,9.242 -22.134,16.043 -3.896,6.136 -12.252,19.139 -21.486,21.793 10.77,-1.456 16.951,-5.238 20.485,-8.479 -3.828,6.755 -13.187,13.089 -19.476,17.244 -6.032,3.986 -10.251,9.942 -12.503,17.165 4.682,-7.017 7.494,-9.942 13.642,-12.333 4.444,-1.729 5.69,-2.137 10.751,-4.651 -6.971,4.002 -10.671,6.129 -13.57,9.494 -2.112,2.452 -3.521,5.109 -4.858,9.322 -1.212,3.819 -3.284,8.882 -6.982,11.52 4.022,-0.272 7.493,-3.161 9.466,-5.2 2.28,-2.356 4.247,-4.815 9.708,-6.64 -4.428,2.925 -6.764,5.544 -8.151,7.31 -1.388,1.766 -7.02,8.002 -9.263,9.858 -4.977,4.12 -7.775,8.466 -9.383,18.872 2.492,-7.349 7.771,-9.921 10.288,-11.317 4.253,-2.359 5.849,-3.24 8.749,-5.387 -5.154,7.302 -10.814,20.667 -17.715,25.679 3.078,-1.091 10.006,-3.781 12.809,-5.935 -2.337,5.016 -7.389,10.579 -10.542,13.492 -3.154,2.914 -5.44,7.706 -6.709,11.676 2.807,-4.043 6.461,-5.551 9.315,-6.984 2.853,-1.433 5.119,-2.64 10.422,-6.496 -4.815,8.216 -12.995,16.836 -21.673,23.324 2.16,-0.205 5.469,-1.664 8.496,-3.423 -14.647,20.518 -31.999,31.474 -49.97,37.459 -14.818,4.935 -33.051,6.801 -46.673,11.723 -13.315,4.811 -23.722,14.057 -30.649,23.471 -3.713,5.046 -5.633,8.634 -7.98,15.045 -19.076,7.705 -32.087,4.644 -53.469,18.329 -10.715,6.858 -26.63,27.748 -38.266,29.539 7.832,0.149 15.142,-1.641 16.932,-2.238 -4.625,3.133 -16.559,8.504 -24.168,9.846 5.818,0.448 12.83,-0.783 21.11,-4.476 -10.294,6.042 -22.046,14.171 -37.371,17.455 -15.665,3.357 -22.825,11.413 -29.986,25.063 6.713,-7.832 15.358,-13.178 19.17,-14.993 4.699,-2.238 10.07,-2.536 13.949,-2.909 -7.385,1.566 -16.336,6.49 -19.469,9.399 -3.133,2.909 -14.322,16.261 -21.333,19.618 5.072,-2.089 7.534,-0.149 13.054,-4.401 -8.951,11.636 -22.98,17.787 -29.539,22.378 -8.951,6.266 -15.217,16.783 -17.902,27.525 2.685,-4.476 5.147,-7.385 8.28,-9.399 -2.909,4.476 -6.266,12.979 -8.728,18.126 5.146,-9.397 17.678,-16.558 26.181,-19.244 z"/>
                                                                </g>
                                                            </svg>
                                                        ),
                                                        colors: ['#120406', '#0a0203', '#db282e'],
                                                        selectedBorder: 'border-red-600 ring-1 ring-red-600/30 bg-red-600/5',
                                                        selectedIcon: 'text-red-600',
                                                        checkBg: 'bg-red-600',
                                                        desc: t('settings.themeRedlavaDesc'),
                                                    },
                                                ].map((themeOption) => {
                                                    const isSelected = appearanceMode === 'manual' && appThemeProp === themeOption.id;
                                                    return (
                                                        <button
                                                            key={themeOption.id}
                                                            onClick={() => {
                                                                setAppTheme?.(themeOption.id);
                                                                // Explicit icon choices are retained across appearance changes
                                                            }}
                                                            className={`relative flex flex-col items-center gap-2 p-4 rounded-lg border-2 transition-all ${isSelected ? themeOption.selectedBorder : 'border-gray-200 dark:border-gray-600 hover:border-gray-400 dark:hover:border-gray-500'}`}
                                                        >
                                                            {/* Color preview strip */}
                                                            <div className="flex w-full h-8 rounded-lg overflow-hidden shadow-inner">
                                                                {themeOption.colors.map((color, i) => (
                                                                    <div key={i} className="flex-1" style={{ backgroundColor: color }} />
                                                                ))}
                                                            </div>
                                                            {/* Icon + Label */}
                                                            <div className="flex items-center gap-2">
                                                                <span className={isSelected ? themeOption.selectedIcon : 'text-gray-500'}>{themeOption.icon}</span>
                                                                <span className="text-sm font-medium">{themeOption.label}</span>
                                                            </div>
                                                            <span className="text-[10px] text-gray-500 text-center leading-tight">{themeOption.desc}</span>
                                                            {/* Selected check */}
                                                            {isSelected && (
                                                                <div className={`absolute top-2 right-2 w-5 h-5 ${themeOption.checkBg} rounded-full flex items-center justify-center`}>
                                                                    <svg className="w-3 h-3 text-white" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                                    </svg>
                                                                </div>
                                                            )}
                                                        </button>
                                                    );
                                                })}
                                            </div>
                                        </div>
                                    )}

                                    {/* Sub-tab: Icons */}
                                    {appearanceSubTab === 'icons' && (
                                        <div id="settings-appearance-panel-icons" role="tabpanel" aria-labelledby="settings-appearance-tab-icons" className="space-y-4">
                                            <p className="text-xs text-gray-500">{t('settings.iconThemeDesc')}</p>
                                            <div className="grid grid-cols-3 gap-3">
                                                {[
                                                    {
                                                        id: 'outline' as IconTheme,
                                                        label: t('settings.iconThemeOutline'),
                                                        desc: t('settings.iconThemeOutlineDesc'),
                                                    },
                                                    {
                                                        id: 'filled' as IconTheme,
                                                        label: t('settings.iconThemeFilled'),
                                                        desc: t('settings.iconThemeFilledDesc'),
                                                    },
                                                    {
                                                        id: 'minimal' as IconTheme,
                                                        label: t('settings.iconThemeMinimal'),
                                                        desc: t('settings.iconThemeMinimalDesc'),
                                                    },
                                                ].map((option) => {
                                                    const effectiveTheme = previewTheme;
                                                    const isSelected = iconTheme === option.id;
                                                    const provider = getIconThemeProvider(option.id, effectiveTheme);
                                                    return (
                                                        <button
                                                            key={option.id}
                                                            onClick={() => {
                                                                setIconTheme(option.id);
                                                                flashSaved();
                                                            }}
                                                            className={`relative flex flex-col items-center gap-2 p-4 rounded-lg border-2 transition-all ${isSelected ? 'border-blue-500 ring-1 ring-blue-500/30 bg-blue-500/5' : 'border-gray-200 dark:border-gray-600 hover:border-gray-400 dark:hover:border-gray-500'}`}
                                                        >
                                                            <div className="flex gap-2 items-center">
                                                                {provider.getFolderIcon(24).icon}
                                                                {provider.getFileIcon('script.js', 24).icon}
                                                                {provider.getFileIcon('style.css', 24).icon}
                                                            </div>
                                                            <div className="flex gap-2 items-center">
                                                                {provider.getFileIcon('photo.png', 24).icon}
                                                                {provider.getFileIcon('report.pdf', 24).icon}
                                                                {provider.getFileIcon('readme.md', 24).icon}
                                                            </div>
                                                            <span className="text-sm font-medium mt-1">{option.label}</span>
                                                            <span className="text-[10px] text-gray-500 text-center leading-tight">{option.desc}</span>
                                                            {isSelected && (
                                                                <div className="absolute top-2 right-2 w-5 h-5 bg-blue-500 rounded-full flex items-center justify-center">
                                                                    <svg className="w-3 h-3 text-white" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                                    </svg>
                                                                </div>
                                                            )}
                                                        </button>
                                                    );
                                                })}
                                            </div>
                                            <div className="border-t border-gray-200 dark:border-gray-700 pt-4">
                                                <CustomIconsManager />
                                            </div>
                                        </div>
                                    )}

                                    {/* Sub-tab: Interface */}
                                    {appearanceSubTab === 'interface' && (
                                        <div id="settings-appearance-panel-interface" role="tabpanel" aria-labelledby="settings-appearance-tab-interface" className="space-y-4">
                                            {/* Language Selector */}
                                            <LanguageSelector
                                                currentLanguage={language}
                                                availableLanguages={availableLanguages}
                                                onSelect={(lang) => {
                                                    setLanguage(lang);
                                                    flashSaved();
                                                }}
                                                label={t('settings.interfaceLanguage')}
                                            />

                                            <div>
                                                <label className="block text-sm font-medium mb-2">{t('settings.fontSize')}</label>
                                                <p className="text-xs text-gray-500 mb-2">{t('settings.fontFamilyDesc')}</p>
                                                <select
                                                    value={fontSelectValue}
                                                    onChange={(e) => {
                                                        const value = e.target.value;
                                                        if (value === CUSTOM_FONT_VALUE) {
                                                            if (fontSelectValue !== CUSTOM_FONT_VALUE) {
                                                                updateSetting('fontFamily', '');
                                                            }
                                                            return;
                                                        }
                                                        updateSetting('fontFamily', value);
                                                    }}
                                                    className="w-full rounded-lg border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500/30"
                                                >
                                                    {FONT_PRESETS.map((preset) => (
                                                        <option key={preset.value} value={preset.value}>
                                                            {preset.label}
                                                            {preset.bundled ? '' : ` • ${t('settings.fontSystemInstall')}`}
                                                        </option>
                                                    ))}
                                                    <option value={CUSTOM_FONT_VALUE}>{t('settings.fontCustomOption')}</option>
                                                </select>
                                                {fontSelectValue === CUSTOM_FONT_VALUE && <input type="text" value={settings.fontFamily} onChange={(e) => updateSetting('fontFamily', e.target.value)} placeholder={t('settings.fontCustomPlaceholder')} className="mt-2 w-full rounded-lg border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 px-3 py-2 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500/30" />}
                                                {selectedFontPreset && !selectedFontPreset.bundled && <p className="text-xs text-gray-500 mt-2">{t('settings.fontSystemInstallHint')}</p>}
                                            </div>

                                            <div>
                                                <div className="flex items-center justify-between gap-4 mb-2">
                                                    <label className="block text-sm font-medium">{t('settings.providerIconSize')}</label>
                                                    <span className="text-sm font-medium text-blue-600 dark:text-blue-400">{settings.introHubIconSize}px</span>
                                                </div>
                                                <div className="flex items-center gap-3">
                                                    <input
                                                        type="range"
                                                        min={MIN_INTRO_HUB_ICON_SIZE}
                                                        max={MAX_INTRO_HUB_ICON_SIZE}
                                                        step={1}
                                                        value={settings.introHubIconSize}
                                                        onChange={(e) => updateSetting('introHubIconSize', clampIntroHubIconSize(Number(e.target.value)))}
                                                        className="flex-1 accent-blue-500"
                                                    />
                                                    <input
                                                        type="number"
                                                        min={MIN_INTRO_HUB_ICON_SIZE}
                                                        max={MAX_INTRO_HUB_ICON_SIZE}
                                                        step={1}
                                                        value={settings.introHubIconSize}
                                                        onChange={(e) => updateSetting('introHubIconSize', clampIntroHubIconSize(Number(e.target.value)))}
                                                        className="w-20 rounded-lg border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 px-2.5 py-1.5 text-sm tabular-nums focus:outline-none focus:ring-2 focus:ring-blue-500/30"
                                                    />
                                                </div>
                                                <div className="mt-1 flex items-center justify-between text-xs text-gray-500">
                                                    <span>{MIN_INTRO_HUB_ICON_SIZE}px</span>
                                                    <span>{MAX_INTRO_HUB_ICON_SIZE}px</span>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-2">{t('settings.providerIconSizeDesc')}</p>
                                                {settings.introHubIconSize !== DEFAULT_INTRO_HUB_ICON_SIZE && (
                                                    <button
                                                        type="button"
                                                        onClick={() => updateSetting('introHubIconSize', DEFAULT_INTRO_HUB_ICON_SIZE)}
                                                        className="mt-2 text-xs text-blue-500 hover:text-blue-400 transition-colors"
                                                    >
                                                        {t('common.reset')}
                                                    </button>
                                                )}
                                            </div>

                                            {/* UI token overrides (docs/UI-TOKENS.md): the file lives in the
                                                config dir, not in the repo, so the panel offers to open it
                                                (creating a documented-defaults example when missing), plus
                                                explicit reload/reset and the applied/rejected counts from
                                                the last load. */}
                                            <div>
                                                <label className="block text-sm font-medium mb-2">{t('settings.uiTokensTitle')}</label>
                                                <p className="text-xs text-gray-500 mb-3">{t('settings.uiTokensDesc')}</p>
                                                <div className="flex items-center gap-2 flex-wrap">
                                                    <button
                                                        type="button"
                                                        onClick={() => void handleOpenUiTokensFile()}
                                                        className="flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-200 border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                                                    >
                                                        {t('settings.uiTokensOpenFile')}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        onClick={() => void uiTokens.reload()}
                                                        className="flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-200 border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                                                    >
                                                        {t('settings.uiTokensReload')}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        onClick={uiTokens.reset}
                                                        className="flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-200 border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                                                    >
                                                        {t('settings.uiTokensReset')}
                                                    </button>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-2">
                                                    {t('settings.uiTokensApplied', { count: uiTokens.appliedCount })}
                                                    {' | '}
                                                    <span className={uiTokens.rejectedCount > 0 ? 'text-amber-600 dark:text-amber-400 font-medium' : undefined}>
                                                        {t('settings.uiTokensRejected', { count: uiTokens.rejectedCount })}
                                                    </span>
                                                </p>
                                            </div>

                                            <div>
                                                <div className="flex items-center justify-between gap-4 mb-2">
                                                    <label className="block text-sm font-medium">{t('settings.fontSize')}</label>
                                                    <span className="text-sm font-medium text-blue-600 dark:text-blue-400">{settings.fontSize}px</span>
                                                </div>
                                                <input type="range" min={MIN_APP_FONT_SIZE} max={MAX_APP_FONT_SIZE} step={1} value={settings.fontSize} onChange={(e) => updateSetting('fontSize', clampAppFontSize(Number(e.target.value)))} className="w-full accent-blue-500" />
                                                <div className="mt-1 flex items-center justify-between text-xs text-gray-500">
                                                    <span>{MIN_APP_FONT_SIZE}px</span>
                                                    <span>{MAX_APP_FONT_SIZE}px</span>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-2">{t('settings.fontSizeDesc')}</p>
                                            </div>

                                            <div>
                                                <label className="block text-sm font-medium mb-2">{t('settings.fontPreview')}</label>
                                                <div
                                                    className="rounded-lg border border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-900/60 px-4 py-3 text-gray-900 dark:text-gray-100"
                                                    style={{
                                                        fontSize: `${settings.fontSize}px`,
                                                        fontFamily: previewFontFamily,
                                                    }}
                                                >
                                                    {t('settings.fontPreview')} - AaBbCcDd 123
                                                </div>
                                                {(settings.fontSize !== 16 || settings.fontFamily !== DEFAULT_APP_FONT_FAMILY) && (
                                                    <button
                                                        type="button"
                                                        onClick={() => {
                                                            updateSetting('fontSize', 16);
                                                            updateSetting('fontFamily', DEFAULT_APP_FONT_FAMILY);
                                                        }}
                                                        className="mt-2 text-xs text-blue-500 hover:text-blue-400 transition-colors"
                                                    >
                                                        {t('settings.fontReset')}
                                                    </button>
                                                )}
                                            </div>

                                            <div className="border-t border-gray-200 dark:border-gray-700 my-4" />

                                            {/* Storage usage thresholds: drive the colour of the
                                                used/total/% triplet on My Servers list view and the
                                                quota bar on grid view. Persisted to vault under
                                                ui_settings.storage_thresholds and shared with the CLI. */}
                                            <div>
                                                <label className="block text-sm font-medium mb-1">{t('settings.storageThresholds')}</label>
                                                <p className="text-xs text-gray-500 mb-3">{t('settings.storageThresholdsDesc')}</p>
                                                <div className="space-y-3">
                                                    <div>
                                                        <div className="flex items-center justify-between gap-4 mb-1">
                                                            <label className="text-xs font-medium text-amber-600 dark:text-amber-400">{t('settings.storageWarn')}</label>
                                                            <span className="text-xs font-medium tabular-nums text-amber-600 dark:text-amber-400">{storageThresholds.warn}%</span>
                                                        </div>
                                                        <input
                                                            type="range"
                                                            min={5}
                                                            max={99}
                                                            step={1}
                                                            value={storageThresholds.warn}
                                                            onChange={(e) => {
                                                                const warn = Math.round(Number(e.target.value));
                                                                const critical = Math.max(storageThresholds.critical, warn + 1);
                                                                setStorageThresholds({ warn, critical });
                                                            }}
                                                            className="w-full accent-amber-500"
                                                        />
                                                    </div>
                                                    <div>
                                                        <div className="flex items-center justify-between gap-4 mb-1">
                                                            <label className="text-xs font-medium text-red-600 dark:text-red-400">{t('settings.storageCritical')}</label>
                                                            <span className="text-xs font-medium tabular-nums text-red-600 dark:text-red-400">{storageThresholds.critical}%</span>
                                                        </div>
                                                        <input
                                                            type="range"
                                                            min={Math.max(6, storageThresholds.warn + 1)}
                                                            max={100}
                                                            step={1}
                                                            value={storageThresholds.critical}
                                                            onChange={(e) => {
                                                                const critical = Math.round(Number(e.target.value));
                                                                setStorageThresholds({ warn: storageThresholds.warn, critical });
                                                            }}
                                                            className="w-full accent-red-500"
                                                        />
                                                    </div>
                                                </div>
                                                {(storageThresholds.warn !== DEFAULT_THRESHOLDS.warn || storageThresholds.critical !== DEFAULT_THRESHOLDS.critical) && (
                                                    <button
                                                        type="button"
                                                        onClick={() => setStorageThresholds(DEFAULT_THRESHOLDS)}
                                                        className="mt-2 text-xs text-blue-500 hover:text-blue-400 transition-colors"
                                                    >
                                                        {t('settings.storageThresholdsReset')}
                                                    </button>
                                                )}
                                            </div>

                                            <div>
                                                <label className="block text-sm font-medium mb-1">{t('settings.myServersDensity')}</label>
                                                <p className="text-xs text-gray-500 mb-2">{t('settings.myServersDensityDesc')}</p>
                                                <div className="inline-flex items-center border border-gray-200 dark:border-gray-600 rounded-lg overflow-hidden">
                                                    <button
                                                        type="button"
                                                        onClick={() => setMyServersDensity('compact')}
                                                        className={`px-3 py-1.5 text-xs transition-colors ${
                                                            myServersDensity === 'compact'
                                                                ? 'bg-blue-50 dark:bg-blue-900/30 text-blue-600 dark:text-blue-400'
                                                                : 'text-gray-500 hover:bg-gray-100 dark:hover:bg-gray-700'
                                                        }`}
                                                        aria-pressed={myServersDensity === 'compact'}
                                                    >
                                                        {t('settings.densityCompact')}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        onClick={() => setMyServersDensity('comfortable')}
                                                        className={`px-3 py-1.5 text-xs transition-colors border-l border-gray-200 dark:border-gray-600 ${
                                                            myServersDensity === 'comfortable'
                                                                ? 'bg-blue-50 dark:bg-blue-900/30 text-blue-600 dark:text-blue-400'
                                                                : 'text-gray-500 hover:bg-gray-100 dark:hover:bg-gray-700'
                                                        }`}
                                                        aria-pressed={myServersDensity === 'comfortable'}
                                                    >
                                                        {t('settings.densityComfortable')}
                                                    </button>
                                                </div>
                                            </div>

                                            <div className="border-t border-gray-200 dark:border-gray-700 my-4" />

                                            <Checkbox
                                                checked={settings.showStatusBar}
                                                onChange={(v) => updateSetting('showStatusBar', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.showStatusBar')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.showStatusBarDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            <Checkbox
                                                checked={settings.showSystemMenu}
                                                onChange={(v) => updateSetting('showSystemMenu', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.showSystemMenuBar')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.showSystemMenuBarDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            <Checkbox
                                                checked={settings.compactMode}
                                                onChange={(v) => updateSetting('compactMode', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.compactMode')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.compactModeDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            <Checkbox
                                                checked={settings.swapPanels}
                                                onChange={(v) => updateSetting('swapPanels', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.swapPanels')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.swapPanelsDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            {/* Card layout: compact vs detailed (toggles storage usage bar on My Servers) */}
                                            <Checkbox
                                                checked={settings.cardLayout === 'detailed'}
                                                onChange={(v) => updateSetting('cardLayout', v ? 'detailed' : 'compact')}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.detailedCards')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.detailedCardsDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            {/* Favourite marker: star (default) vs heart. Shared with the CLI
                                                profiles table via the app_settings vault key (#270). */}
                                            <Checkbox
                                                checked={settings.favoriteMarker === 'heart'}
                                                onChange={(v) => updateSetting('favoriteMarker', v ? 'heart' : 'star')}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.favoriteHeart')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.favoriteHeartDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            {/* Health check on the Add Services list/All view. Also toggleable
                                                by double-clicking the Check button on that tab. */}
                                            <Checkbox
                                                checked={settings.discoverHealthCheck}
                                                onChange={(v) => updateSetting('discoverHealthCheck', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.discoverHealthCheck')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.discoverHealthCheckDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            <Checkbox
                                                checked={settings.showToastNotifications}
                                                onChange={(v) => updateSetting('showToastNotifications', v)}
                                                label={
                                                    <div>
                                                        <p className="font-medium">{t('settings.toastNotifications')}</p>
                                                        <p className="text-sm text-gray-500">{t('settings.toastNotificationsDesc')}</p>
                                                    </div>
                                                }
                                            />

                                            <GuiPresentationSettings value={normalizeGuiPresentation(settings.guiPresentation)} onChange={value => updateSetting('guiPresentation', value)} />

                                            {/* Visible Columns */}
                                            <div className="border-t border-gray-200 dark:border-gray-700 my-4" />
                                            <div>
                                                <label className="block text-sm font-medium mb-2">{t('settings.visibleColumns')}</label>
                                                <p className="text-xs text-gray-500 mb-3">{t('settings.visibleColumnsDesc')}</p>
                                                <div className="space-y-2">
                                                    {[
                                                        {
                                                            key: 'name',
                                                            label: t('settings.columnName'),
                                                            disabled: true,
                                                        },
                                                        {
                                                            key: 'size',
                                                            label: t('settings.columnSize'),
                                                            disabled: false,
                                                        },
                                                        {
                                                            key: 'type',
                                                            label: t('settings.columnType'),
                                                            disabled: false,
                                                        },
                                                        {
                                                            key: 'permissions',
                                                            label: t('settings.columnPermissions'),
                                                            disabled: false,
                                                        },
                                                        {
                                                            key: 'modified',
                                                            label: t('settings.columnModified'),
                                                            disabled: false,
                                                        },
                                                    ].map((col) => (
                                                        <div key={col.key} className={col.disabled ? 'opacity-60' : ''}>
                                                            <Checkbox
                                                                checked={col.disabled || (settings.visibleColumns || []).includes(col.key)}
                                                                disabled={col.disabled}
                                                                onChange={() => {
                                                                    const current = settings.visibleColumns || ['name', 'size', 'type', 'permissions', 'modified'];
                                                                    const updated = current.includes(col.key) ? current.filter((c: string) => c !== col.key) : [...current, col.key];
                                                                    updateSetting('visibleColumns', updated);
                                                                }}
                                                                label={<span className="text-sm">{col.label}</span>}
                                                            />
                                                        </div>
                                                    ))}
                                                </div>
                                            </div>
                                        </div>
                                    )}

                                    {/* Sub-tab: Backgrounds */}
                                    {appearanceSubTab === 'backgrounds' && (
                                        <div id="settings-appearance-panel-backgrounds" role="tabpanel" aria-labelledby="settings-appearance-tab-backgrounds" className="space-y-6">
                                            {/* App Background Pattern */}
                                            <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                                <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                                    <h4 className="font-medium flex items-center gap-2 text-sm">
                                                        <Palette size={14} className="text-gray-500" />
                                                        {t('settings.appBackgroundPattern')}
                                                    </h4>
                                                </div>
                                                <div className="p-4">
                                                    <p className="text-xs text-gray-500 mb-3">{t('settings.appBackgroundPatternDesc')}</p>
                                                    <div className="grid grid-cols-4 gap-2">
                                                        {APP_BACKGROUND_PATTERNS.map((pattern) => {
                                                            const currentId = localStorage.getItem(APP_BACKGROUND_KEY) || DEFAULT_APP_BACKGROUND;
                                                            const isSelected = currentId === pattern.id;
                                                            return (
                                                                <button
                                                                    key={pattern.id}
                                                                    onClick={() => {
                                                                        localStorage.setItem(APP_BACKGROUND_KEY, pattern.id);
                                                                        flashSaved();
                                                                        window.dispatchEvent(new CustomEvent('app-background-changed', { detail: pattern.id }));
                                                                    }}
                                                                    className={`relative h-16 rounded-lg border-2 overflow-hidden transition-all ${isSelected ? 'border-blue-500 ring-1 ring-blue-500/30' : 'border-gray-300 dark:border-gray-600 hover:border-gray-400 dark:hover:border-gray-500'}`}
                                                                    title={t(pattern.nameKey)}
                                                                >
                                                                    <div className="absolute inset-0 bg-gradient-to-br from-gray-100 to-gray-200 dark:from-gray-800 dark:to-gray-900">
                                                                        {pattern.svg &&
                                                                            (() => {
                                                                                const lockPattern = LOCK_SCREEN_PATTERNS.find((p) => p.id === pattern.id);
                                                                                return lockPattern?.svg ? (
                                                                                    <div
                                                                                        className="absolute inset-0 opacity-10 invert dark:invert-0"
                                                                                        style={{
                                                                                            backgroundImage: lockPattern.svg,
                                                                                        }}
                                                                                    />
                                                                                ) : null;
                                                                            })()}
                                                                    </div>
                                                                    <div className="absolute inset-0 flex items-end justify-center pb-1">
                                                                        <span className="text-[9px] text-gray-600 dark:text-gray-300 font-medium">{t(pattern.nameKey)}</span>
                                                                    </div>
                                                                    {isSelected && (
                                                                        <div className="absolute top-1 right-1 w-4 h-4 bg-blue-500 rounded-full flex items-center justify-center">
                                                                            <svg className="w-2.5 h-2.5 text-white" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                                                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                                            </svg>
                                                                        </div>
                                                                    )}
                                                                </button>
                                                            );
                                                        })}
                                                    </div>
                                                </div>
                                            </div>

                                            {/* Lock Screen Pattern */}
                                            <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                                <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                                    <h4 className="font-medium flex items-center gap-2 text-sm">
                                                        <Palette size={14} className="text-gray-500" />
                                                        {t('settings.lockScreenPattern')}
                                                    </h4>
                                                </div>
                                                <div className="p-4">
                                                    <div className="grid grid-cols-4 gap-2">
                                                        {LOCK_SCREEN_PATTERNS.map((pattern) => {
                                                            const currentId = localStorage.getItem('aeroftp_lock_pattern') || 'hexagon';
                                                            const isSelected = currentId === pattern.id;
                                                            return (
                                                                <button
                                                                    key={pattern.id}
                                                                    onClick={() => {
                                                                        localStorage.setItem('aeroftp_lock_pattern', pattern.id);
                                                                        flashSaved();
                                                                    }}
                                                                    className={`relative h-16 rounded-lg border-2 overflow-hidden transition-all ${isSelected ? 'border-emerald-500 ring-1 ring-emerald-500/30' : 'border-gray-300 dark:border-gray-600 hover:border-gray-400 dark:hover:border-gray-500'}`}
                                                                    title={t(pattern.nameKey)}
                                                                >
                                                                    <div className="absolute inset-0 bg-gradient-to-br from-gray-100 to-gray-200 dark:from-gray-800 dark:to-gray-900">{pattern.svg && <div className="absolute inset-0 opacity-10 invert dark:invert-0" style={{ backgroundImage: pattern.svg }} />}</div>
                                                                    <div className="absolute inset-0 flex items-end justify-center pb-1">
                                                                        <span className="text-[9px] text-gray-600 dark:text-gray-300 font-medium">{t(pattern.nameKey)}</span>
                                                                    </div>
                                                                    {isSelected && (
                                                                        <div className="absolute top-1 right-1 w-4 h-4 bg-emerald-500 rounded-full flex items-center justify-center">
                                                                            <svg className="w-2.5 h-2.5 text-white" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                                                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                                            </svg>
                                                                        </div>
                                                                    )}
                                                                </button>
                                                            );
                                                        })}
                                                    </div>
                                                </div>
                                            </div>

                                            {/* Image Preview Transparency Background (discussion #270) */}
                                            <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                                <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                                    <h4 className="font-medium flex items-center gap-2 text-sm">
                                                        <Image size={14} className="text-gray-500" />
                                                        {t('settings.imagePreviewBg')}
                                                    </h4>
                                                </div>
                                                <div className="p-4">
                                                    <p className="text-xs text-gray-500 mb-3">{t('settings.imagePreviewBgDesc')}</p>
                                                    {(() => {
                                                        const current = readImagePreviewBg();
                                                        const isCustom = !IMAGE_PREVIEW_BG_PRESETS.some((p) => p.id === current);
                                                        return (
                                                            <div className="flex flex-wrap items-center gap-2">
                                                                {IMAGE_PREVIEW_BG_PRESETS.map((preset) => {
                                                                    const isSelected = current === preset.id;
                                                                    return (
                                                                        <button
                                                                            key={preset.id}
                                                                            onClick={() => { writeImagePreviewBg(preset.id); flashSaved(); }}
                                                                            className={`relative h-12 w-16 rounded-lg border-2 overflow-hidden transition-all ${isSelected ? 'border-blue-500 ring-1 ring-blue-500/30' : 'border-gray-300 dark:border-gray-600 hover:border-gray-400 dark:hover:border-gray-500'}`}
                                                                            title={t(preset.nameKey)}
                                                                        >
                                                                            <div className="absolute inset-0" style={resolveImagePreviewBgStyle(preset.id)} />
                                                                            <div className="absolute inset-0 flex items-end justify-center pb-0.5">
                                                                                <span className="text-[9px] font-medium text-gray-700 dark:text-gray-200 bg-white/70 dark:bg-black/40 px-1 rounded">{t(preset.nameKey)}</span>
                                                                            </div>
                                                                            {isSelected && (
                                                                                <div className="absolute top-1 right-1 w-3.5 h-3.5 bg-blue-500 rounded-full flex items-center justify-center">
                                                                                    <svg className="w-2 h-2 text-white" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                                                    </svg>
                                                                                </div>
                                                                            )}
                                                                        </button>
                                                                    );
                                                                })}
                                                                <label
                                                                    className={`relative h-12 w-16 rounded-lg border-2 overflow-hidden cursor-pointer transition-all ${isCustom ? 'border-blue-500 ring-1 ring-blue-500/30' : 'border-gray-300 dark:border-gray-600 hover:border-gray-400 dark:hover:border-gray-500'}`}
                                                                    title={t('settings.imagePreviewBgCustom')}
                                                                >
                                                                    <div className="absolute inset-0" style={{ backgroundColor: resolveImagePreviewBgHex(current) }} />
                                                                    <div className="absolute inset-0 flex items-end justify-center pb-0.5">
                                                                        <span className="text-[9px] font-medium text-gray-700 dark:text-gray-200 bg-white/70 dark:bg-black/40 px-1 rounded">{t('settings.imagePreviewBgCustom')}</span>
                                                                    </div>
                                                                    <input
                                                                        type="color"
                                                                        value={resolveImagePreviewBgHex(current)}
                                                                        onChange={(e) => { writeImagePreviewBg(e.target.value); flashSaved(); }}
                                                                        className="absolute inset-0 opacity-0 cursor-pointer"
                                                                        aria-label={t('settings.imagePreviewBgCustom')}
                                                                    />
                                                                </label>
                                                            </div>
                                                        );
                                                    })()}
                                                </div>
                                            </div>
                                        </div>
                                    )}
                                </div>
                            )}

                            {activeTab === 'security' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.security')}</h3>

                                    {/* Master Password Section */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-4">
                                        <div className="flex items-start gap-3">
                                            <div className="p-2 bg-emerald-100 dark:bg-emerald-900/30 text-emerald-600 dark:text-emerald-400 rounded-lg">
                                                <ShieldCheck size={24} />
                                            </div>
                                            <div>
                                                <h4 className="font-medium text-base">{t('settings.masterPassword')}</h4>
                                                <p className="text-sm text-gray-500 mt-1">{t('settings.masterPasswordDesc')}</p>
                                                {/* F-012 W2: disambiguate the three passwords. The master
                                                    password protects only this device's vault; it does NOT
                                                    make accounts/backups portable to another machine. */}
                                                <p className="text-xs text-gray-400 dark:text-gray-500 mt-1">{t('settings.masterPasswordScopeNote')}</p>
                                            </div>
                                        </div>

                                        {/* Status Badge */}
                                        <div className="flex items-center gap-2">
                                            <span className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-xs font-medium ${masterPasswordStatus?.is_set ? 'bg-emerald-100 text-emerald-700 dark:bg-emerald-900/30 dark:text-emerald-400' : 'bg-amber-100 text-amber-700 dark:bg-amber-900/30 dark:text-amber-400'}`}>
                                                {masterPasswordStatus?.is_set ? (
                                                    <>
                                                        <ShieldCheck size={12} />
                                                        {t('settings.masterPasswordEnabled')}
                                                    </>
                                                ) : (
                                                    <>
                                                        <Shield size={12} />
                                                        {t('settings.masterPasswordDisabled')}
                                                    </>
                                                )}
                                            </span>
                                            {masterPasswordStatus?.is_set && masterPasswordStatus.timeout_seconds > 0 && (
                                                <span className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-xs font-medium bg-blue-100 text-blue-700 dark:bg-blue-900/30 dark:text-blue-400">
                                                    <Clock size={12} />
                                                    {t('settings.autoLockEnabled', {
                                                        minutes: Math.floor(masterPasswordStatus.timeout_seconds / 60),
                                                    })}
                                                </span>
                                            )}
                                        </div>

                                        {/* Error/Success Messages */}
                                        {masterPasswordError && <div className="p-3 bg-red-50 dark:bg-red-900/20 border border-red-200 dark:border-red-800 rounded-lg text-red-600 dark:text-red-400 text-sm">{masterPasswordError}</div>}
                                        {masterPasswordSuccess && <div className="p-3 bg-emerald-50 dark:bg-emerald-900/20 border border-emerald-200 dark:border-emerald-800 rounded-lg text-emerald-600 dark:text-emerald-400 text-sm">{masterPasswordSuccess}</div>}

                                        {/* Set/Change Master Password Form */}
                                        <div className="pt-4 border-t border-gray-200 dark:border-gray-700 space-y-4">
                                            {masterPasswordStatus?.is_set && (
                                                <div>
                                                    <label className="block text-sm font-medium text-gray-700 dark:text-gray-300 mb-1">{t('settings.currentPassword')}</label>
                                                    <div className="relative">
                                                        <input type={showMasterPassword ? 'text' : 'password'} value={currentMasterPassword} onChange={(e) => setCurrentMasterPassword(e.target.value)} className="w-full px-3 py-2 pr-10 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm" placeholder={t('settings.passwordPlaceholder')} />
                                                        <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowMasterPassword(!showMasterPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600">
                                                            {showMasterPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                                        </button>
                                                    </div>
                                                </div>
                                            )}

                                            <div>
                                                <label className="block text-sm font-medium text-gray-700 dark:text-gray-300 mb-1">{masterPasswordStatus?.is_set ? t('settings.newPassword') : t('settings.setPassword')}</label>
                                                <div className="relative">
                                                    <input type={showMasterPassword ? 'text' : 'password'} value={newMasterPassword} onChange={(e) => setNewMasterPassword(e.target.value)} className="w-full px-3 py-2 pr-10 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm" placeholder={t('settings.passwordPlaceholder')} />
                                                    <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowMasterPassword(!showMasterPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600">
                                                        {showMasterPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                                    </button>
                                                </div>
                                                <p className="mt-1 text-xs text-gray-500">{t('settings.passwordRequirements')}</p>
                                                <div className="mt-2">
                                                    <PasswordStrengthBar password={newMasterPassword} />
                                                </div>
                                            </div>

                                            <div>
                                                <label className="block text-sm font-medium text-gray-700 dark:text-gray-300 mb-1">{t('settings.confirmPassword')}</label>
                                                <div className="relative">
                                                    <input type={showMasterPassword ? 'text' : 'password'} value={confirmMasterPassword} onChange={(e) => setConfirmMasterPassword(e.target.value)} className="w-full px-3 py-2 pr-10 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm" placeholder={t('settings.confirmPasswordPlaceholder')} />
                                                    <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowMasterPassword(!showMasterPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600">
                                                        {showMasterPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                                    </button>
                                                </div>
                                                <PasswordMatchHint password={newMasterPassword} confirm={confirmMasterPassword} />
                                            </div>

                                            {/* Auto-lock Timeout */}
                                            <div>
                                                <label className="block text-sm font-medium text-gray-700 dark:text-gray-300 mb-1">{t('settings.autoLockTimeout')}</label>
                                                <div className="flex items-center gap-3">
                                                    <input
                                                        type="range"
                                                        min="0"
                                                        max="60"
                                                        step="5"
                                                        value={autoLockTimeout}
                                                        onChange={async (e) => {
                                                            const mins = parseInt(e.target.value);
                                                            setAutoLockTimeout(mins);
                                                            // Auto-save when master password is already set
                                                            if (masterPasswordStatus?.is_set) {
                                                                try {
                                                                    await invoke('set_auto_lock_timeout', {
                                                                        timeoutSeconds: mins * 60,
                                                                    });
                                                                    setMasterPasswordStatus((prev) => (prev ? { ...prev, timeout_seconds: mins * 60 } : prev));
                                                                } catch {
                                                                    /* best-effort */
                                                                }
                                                            }
                                                        }}
                                                        className="flex-1 accent-emerald-500"
                                                    />
                                                    <span className="w-20 text-sm font-medium text-gray-700 dark:text-gray-300 text-right">{autoLockTimeout === 0 ? t('settings.autoLockDisabled') : `${autoLockTimeout} min`}</span>
                                                </div>
                                                <p className="mt-1 text-xs text-gray-500">{t('settings.autoLockDesc')}</p>
                                            </div>

                                            {/* Action Buttons */}
                                            <div className="flex gap-3 pt-2">
                                                <button
                                                    onClick={async () => {
                                                        setMasterPasswordError('');
                                                        setMasterPasswordSuccess('');

                                                        // Validation
                                                        if (newMasterPassword.length < 8) {
                                                            setMasterPasswordError(t('settings.passwordTooShort'));
                                                            return;
                                                        }
                                                        if (newMasterPassword !== confirmMasterPassword) {
                                                            setMasterPasswordError(t('settings.passwordMismatch'));
                                                            return;
                                                        }

                                                        setIsSettingPassword(true);
                                                        setPasswordBtnState('encrypting');
                                                        try {
                                                            const timeoutSeconds = autoLockTimeout * 60;
                                                            if (masterPasswordStatus?.is_set) {
                                                                // Change password + sync timeout
                                                                await invoke('change_master_password', {
                                                                    oldPassword: currentMasterPassword,
                                                                    newPassword: newMasterPassword,
                                                                });
                                                                await invoke('set_auto_lock_timeout', {
                                                                    timeoutSeconds: timeoutSeconds,
                                                                });
                                                                setMasterPasswordSuccess(t('settings.passwordChanged'));
                                                            } else {
                                                                // Enable master password
                                                                await invoke('enable_master_password', {
                                                                    password: newMasterPassword,
                                                                    timeoutSeconds,
                                                                });
                                                                setMasterPasswordSuccess(t('settings.passwordSet'));
                                                            }
                                                            // Refresh status
                                                            const status = await invoke<{
                                                                master_mode: boolean;
                                                                is_locked: boolean;
                                                                timeout_seconds: number;
                                                            }>('get_credential_store_status');
                                                            setMasterPasswordStatus({
                                                                is_set: status.master_mode,
                                                                is_locked: status.is_locked,
                                                                timeout_seconds: Number(status.timeout_seconds),
                                                            });
                                                            dispatchMasterPasswordChanged({
                                                                enabled: status.master_mode,
                                                                isLocked: status.is_locked,
                                                                timeoutSeconds: Number(status.timeout_seconds),
                                                            });
                                                            // Clear form
                                                            setNewMasterPassword('');
                                                            setConfirmMasterPassword('');
                                                            setCurrentMasterPassword('');
                                                            // Show "done" state for 1 second
                                                            setPasswordBtnState('done');
                                                            setIsSettingPassword(false);
                                                            setTimeout(() => setPasswordBtnState('idle'), 1000);
                                                        } catch (err) {
                                                            setMasterPasswordError(String(err));
                                                            setIsSettingPassword(false);
                                                            setPasswordBtnState('idle');
                                                        }
                                                    }}
                                                    disabled={isSettingPassword || passwordBtnState === 'done'}
                                                    className={`px-4 py-2 min-w-[160px] rounded-lg text-sm font-medium transition-colors flex items-center justify-center gap-2 ${passwordBtnState === 'done' ? 'bg-emerald-500 text-white' : 'bg-emerald-600 hover:bg-emerald-700 disabled:bg-emerald-400 text-white'}`}
                                                >
                                                    {passwordBtnState === 'encrypting' ? (
                                                        <>
                                                            <svg className="h-4 w-4" viewBox="0 0 100 100" fill="currentColor">
                                                                <path d="M31.6,3.5C5.9,13.6-6.6,42.7,3.5,68.4c10.1,25.7,39.2,38.3,64.9,28.1l-3.1-7.9c-21.3,8.4-45.4-2-53.8-23.3c-8.4-21.3,2-45.4,23.3-53.8L31.6,3.5z">
                                                                    <animateTransform attributeName="transform" type="rotate" dur="2s" from="0 50 50" to="360 50 50" repeatCount="indefinite" />
                                                                </path>
                                                                <path d="M42.3,39.6c5.7-4.3,13.9-3.1,18.1,2.7c4.3,5.7,3.1,13.9-2.7,18.1l4.1,5.5c8.8-6.5,10.6-19,4.1-27.7c-6.5-8.8-19-10.6-27.7-4.1L42.3,39.6z">
                                                                    <animateTransform attributeName="transform" type="rotate" dur="1s" from="0 50 50" to="-360 50 50" repeatCount="indefinite" />
                                                                </path>
                                                                <path d="M82,35.7C74.1,18,53.4,10.1,35.7,18S10.1,46.6,18,64.3l7.6-3.4c-6-13.5,0-29.3,13.5-35.3s29.3,0,35.3,13.5L82,35.7z">
                                                                    <animateTransform attributeName="transform" type="rotate" dur="2s" from="0 50 50" to="360 50 50" repeatCount="indefinite" />
                                                                </path>
                                                            </svg>
                                                            {t('settings.encrypting')}
                                                        </>
                                                    ) : passwordBtnState === 'done' ? (
                                                        <>
                                                            <svg className="w-4 h-4" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2.5} d="M5 13l4 4L19 7" />
                                                            </svg>
                                                            {masterPasswordStatus?.is_set ? t('settings.passwordChanged') : t('settings.passwordSet')}
                                                        </>
                                                    ) : masterPasswordStatus?.is_set ? (
                                                        t('settings.changePassword')
                                                    ) : (
                                                        t('settings.setPassword')
                                                    )}
                                                </button>

                                                {masterPasswordStatus?.is_set && (
                                                    <button
                                                        onClick={() => {
                                                            if (!currentMasterPassword) {
                                                                setMasterPasswordError(t('settings.enterCurrentPassword'));
                                                                return;
                                                            }
                                                            setRemovePasswordConfirm(true);
                                                        }}
                                                        className="px-4 py-2 bg-red-100 hover:bg-red-200 text-red-700 dark:bg-red-900/30 dark:hover:bg-red-900/50 dark:text-red-400 rounded-lg text-sm font-medium transition-colors"
                                                    >
                                                        {t('settings.removePassword')}
                                                    </button>
                                                )}
                                                {removePasswordConfirm && (
                                                    <ConfirmDialog
                                                        message={t('settings.confirmRemovePassword')}
                                                        confirmLabel={t('settings.removePassword')}
                                                        confirmColor="red"
                                                        onConfirm={async () => {
                                                            setRemovePasswordConfirm(false);
                                                            try {
                                                                await invoke('disable_master_password', {
                                                                    password: currentMasterPassword,
                                                                });
                                                                const status = await invoke<{
                                                                    master_mode: boolean;
                                                                    is_locked: boolean;
                                                                    timeout_seconds: number;
                                                                }>('get_credential_store_status');
                                                                setMasterPasswordStatus({
                                                                    is_set: status.master_mode,
                                                                    is_locked: status.is_locked,
                                                                    timeout_seconds: Number(status.timeout_seconds),
                                                                });
                                                                dispatchMasterPasswordChanged({
                                                                    enabled: status.master_mode,
                                                                    isLocked: status.is_locked,
                                                                    timeoutSeconds: Number(status.timeout_seconds),
                                                                });
                                                                setCurrentMasterPassword('');
                                                                setMasterPasswordSuccess(t('settings.passwordRemoved'));
                                                            } catch (err) {
                                                                setMasterPasswordError(String(err));
                                                            }
                                                        }}
                                                        onCancel={() => setRemovePasswordConfirm(false)}
                                                    />
                                                )}
                                            </div>
                                        </div>
                                    </div>

                                    {/* AeroVault Overlay Timeout */}
                                    <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                        <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                            <h4 className="font-medium flex items-center gap-2 text-sm">
                                                <Lock size={14} className="text-gray-500" />
                                                {t('settings.aerovaultOverlayTimeoutTitle')}
                                            </h4>
                                        </div>
                                        <div className="p-4 space-y-3">
                                            <p className="text-xs text-gray-500 dark:text-gray-400">{t('settings.aerovaultOverlayTimeoutDesc')}</p>
                                            <div className="flex items-center gap-3">
                                                <input
                                                    type="range"
                                                    min={1}
                                                    max={240}
                                                    step={1}
                                                    value={aeroVaultOverlayTimeoutMin}
                                                    onChange={async (e) => {
                                                        const mins = Math.max(1, parseInt(e.target.value) || 1);
                                                        setAeroVaultOverlayTimeoutMin(mins);
                                                        try {
                                                            await invoke<number>('aerovault_overlay_set_idle_timeout', { seconds: mins * 60 });
                                                        } catch {
                                                            /* best-effort persist */
                                                        }
                                                    }}
                                                    className="flex-1 accent-emerald-500"
                                                />
                                                <span className="w-20 text-sm font-medium text-gray-700 dark:text-gray-300 text-right">{`${aeroVaultOverlayTimeoutMin} min`}</span>
                                            </div>
                                        </div>
                                    </div>

                                    {/* Security Info */}
                                    <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                        <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                            <h4 className="font-medium flex items-center gap-2 text-sm">
                                                <Key size={14} className="text-gray-500" />
                                                {t('settings.encryptionDetails')}
                                            </h4>
                                        </div>
                                        <div className="p-4 space-y-3">
                                            <div className="flex items-start gap-3">
                                                <div className="w-5 h-5 rounded-full bg-emerald-100 dark:bg-emerald-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                    <svg className="w-3 h-3 text-emerald-600 dark:text-emerald-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                    </svg>
                                                </div>
                                                <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityArgon2')}</span>
                                            </div>
                                            <div className="flex items-start gap-3">
                                                <div className="w-5 h-5 rounded-full bg-emerald-100 dark:bg-emerald-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                    <svg className="w-3 h-3 text-emerald-600 dark:text-emerald-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                    </svg>
                                                </div>
                                                <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityAES')}</span>
                                            </div>
                                            <div className="flex items-start gap-3">
                                                <div className="w-5 h-5 rounded-full bg-emerald-100 dark:bg-emerald-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                    <svg className="w-3 h-3 text-emerald-600 dark:text-emerald-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                    </svg>
                                                </div>
                                                <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityHMAC')}</span>
                                            </div>
                                            <div className="flex items-start gap-3">
                                                <div className="w-5 h-5 rounded-full bg-emerald-100 dark:bg-emerald-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                    <svg className="w-3 h-3 text-emerald-600 dark:text-emerald-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                    </svg>
                                                </div>
                                                <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityZeroize')}</span>
                                            </div>
                                        </div>
                                    </div>

                                    {/* Two-Factor Authentication (2FA) */}
                                    <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-4">
                                        <div className="flex items-start gap-3">
                                            <div className="p-2 bg-blue-100 dark:bg-blue-900/30 text-blue-600 dark:text-blue-400 rounded-lg">
                                                <Shield size={24} />
                                            </div>
                                            <div className="flex-1">
                                                <h4 className="font-medium text-base">{t('security.totp.setup')}</h4>
                                                <p className="text-sm text-gray-500 mt-1">{totpEnabled ? t('security.totp.enabled') : t('security.totp.enterCode').split('.')[0] + '.'}</p>
                                            </div>
                                        </div>

                                        {/* Status Badge */}
                                        <div className="flex items-center gap-2">
                                            <span className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-xs font-medium ${totpEnabled ? 'bg-emerald-100 text-emerald-700 dark:bg-emerald-900/30 dark:text-emerald-400' : 'bg-gray-100 text-gray-500 dark:bg-gray-800 dark:text-gray-400'}`}>
                                                <Shield size={12} />
                                                {totpEnabled ? t('security.totp.active') : t('security.totp.inactive')}
                                            </span>
                                        </div>

                                        {!totpEnabled ? (
                                            <button
                                                onClick={() => setShowTotpSetup(true)}
                                                className="flex items-center gap-2 px-4 py-2 rounded-lg text-sm font-medium
                                                bg-blue-600 text-white hover:bg-blue-700 transition-colors"
                                            >
                                                <Shield size={14} />
                                                {t('security.totp.enable')}
                                            </button>
                                        ) : (
                                            <div className="space-y-3">
                                                {!showTotpDisable ? (
                                                    <button
                                                        onClick={() => setShowTotpDisable(true)}
                                                        className="flex items-center gap-2 px-4 py-2 rounded-lg text-sm font-medium
                                                        bg-red-600/10 text-red-500 hover:bg-red-600/20 transition-colors"
                                                    >
                                                        {t('security.totp.disable')}
                                                    </button>
                                                ) : (
                                                    <div className="space-y-2 p-3 rounded-lg border border-red-200 dark:border-red-800 bg-red-50 dark:bg-red-900/10">
                                                        <p className="text-sm text-red-600 dark:text-red-400">{t('security.totp.disableConfirm')}</p>
                                                        <input
                                                            type="text"
                                                            value={totpDisableCode}
                                                            onChange={(e) => setTotpDisableCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
                                                            placeholder="000000"
                                                            maxLength={6}
                                                            className="w-full text-center text-xl font-mono tracking-[0.3em] py-2 rounded-lg
                                                            bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 text-sm"
                                                        />
                                                        {totpDisableError && <p className="text-xs text-red-500">{totpDisableError}</p>}
                                                        <div className="flex gap-2">
                                                            <button
                                                                onClick={() => {
                                                                    setShowTotpDisable(false);
                                                                    setTotpDisableCode('');
                                                                    setTotpDisableError('');
                                                                }}
                                                                className="flex-1 py-1.5 rounded text-sm bg-gray-200 dark:bg-gray-700 text-gray-600 dark:text-gray-300"
                                                            >
                                                                {t('security.totp.back')}
                                                            </button>
                                                            <button
                                                                onClick={async () => {
                                                                    try {
                                                                        const ok = await invoke<boolean>('totp_disable', { code: totpDisableCode });
                                                                        if (ok) {
                                                                            // Remove TOTP secret from credential vault
                                                                            invoke('delete_credential', {
                                                                                account: 'totp_secret',
                                                                            }).catch((err) => console.error('Failed to remove TOTP secret from vault:', err));
                                                                            setTotpEnabled(false);
                                                                            setShowTotpDisable(false);
                                                                            setTotpDisableCode('');
                                                                            setTotpDisableError('');
                                                                        } else {
                                                                            setTotpDisableError(t('security.totp.invalidCode'));
                                                                        }
                                                                    } catch (e) {
                                                                        setTotpDisableError(String(e));
                                                                    }
                                                                }}
                                                                disabled={totpDisableCode.length !== 6}
                                                                className="flex-1 py-1.5 rounded text-sm bg-red-600 text-white disabled:opacity-50"
                                                            >
                                                                {t('security.totp.disable')}
                                                            </button>
                                                        </div>
                                                    </div>
                                                )}
                                            </div>
                                        )}
                                    </div>
                                </div>
                            )}

                            {/* TOTP Setup Modal */}
                            <TotpSetup
                                isOpen={showTotpSetup}
                                onClose={() => setShowTotpSetup(false)}
                                onEnabled={(secret) => {
                                    setTotpEnabled(true);
                                    setShowTotpSetup(false);
                                    // Store TOTP secret in credential vault for persistence across restarts
                                    invoke('store_credential', {
                                        account: 'totp_secret',
                                        password: secret,
                                    }).catch((err) => {
                                        console.error('Failed to persist TOTP secret to vault:', err);
                                    });
                                }}
                            />

                            {activeTab === 'backup' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.backup')}</h3>

                                    {/* #270 (Ehud wishlist): Interoperability & Backup table. Each row opens
                                        the unified Export/Import dialog in the right mode; the Full Backup row
                                        reveals the inline keystore panel below (reveal-inline, #214 untouched). */}
                                    <div>
                                        <div className="text-xs font-semibold text-gray-500 uppercase tracking-wide mb-2">{t('settings.backupTableTitle')}</div>
                                        <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-x-auto">
                                            <table className="w-full text-sm">
                                                <thead>
                                                    <tr className="bg-gray-50 dark:bg-gray-700/50 text-left text-[11px] uppercase tracking-wide text-gray-500">
                                                        <th className="px-4 py-2 font-medium">{t('settings.backupColApp')}</th>
                                                        <th className="px-3 py-2 font-medium w-44">{t('settings.backupColFormat')}</th>
                                                        <th className="px-4 py-2 font-medium text-center w-28">{t('settings.backupColImport')} / {t('settings.backupColExport')}</th>
                                                    </tr>
                                                </thead>
                                                <tbody className="divide-y divide-gray-200 dark:divide-gray-700">
                                                    {/* AeroFTP Full Backup: reveal the inline keystore panel below */}
                                                    <tr>
                                                        <td className="px-4 py-3">
                                                            <div className="flex items-center gap-2.5">
                                                                <div className="w-8 h-8 rounded-lg bg-blue-100 dark:bg-blue-900/30 flex items-center justify-center shrink-0"><Key size={16} className="text-blue-600 dark:text-blue-400" /></div>
                                                                <div>
                                                                    <div className="font-medium text-gray-800 dark:text-gray-100">{t('settings.backupRowFullBackup')}</div>
                                                                    <div className="text-xs text-gray-500 dark:text-gray-400">{t('settings.backupRowFullBackupDesc')}</div>
                                                                </div>
                                                            </div>
                                                        </td>
                                                        <td className="px-4 py-3"><code className={backupFmtChip}>.aeroftp-keystore</code></td>
                                                        <td className="px-4 py-3"><div className="flex items-center justify-center gap-2"><button onClick={() => setKeystoreAction('import')} className={backupCellBtn} title={t('settings.importKeystore')}><Upload size={14} /></button><button onClick={() => setKeystoreAction('export')} className={backupCellBtn} title={t('settings.exportKeystore')}><Download size={14} /></button></div></td>
                                                    </tr>
                                                    {/* AeroFTP Servers Only: .aeroftp via the unified dialog */}
                                                    <tr>
                                                        <td className="px-4 py-3">
                                                            <div className="flex items-center gap-2.5">
                                                                <div className="w-8 h-8 rounded-lg bg-indigo-100 dark:bg-indigo-900/30 flex items-center justify-center shrink-0"><Server size={16} className="text-indigo-600 dark:text-indigo-400" /></div>
                                                                <div>
                                                                    <div className="font-medium text-gray-800 dark:text-gray-100">{t('settings.backupRowServersOnly')}</div>
                                                                    <div className="text-xs text-gray-500 dark:text-gray-400">{t('settings.backupRowServersOnlyDesc')}</div>
                                                                </div>
                                                            </div>
                                                        </td>
                                                        <td className="px-4 py-3"><code className={backupFmtChip}>.aeroftp</code></td>
                                                        <td className="px-4 py-3"><div className="flex items-center justify-center gap-2"><button onClick={() => openExportImport('import')} className={backupCellBtn} title={t('settings.importServers')}><Upload size={14} /></button><button onClick={() => openExportImport('export')} className={backupCellBtn} title={t('settings.exportServers')}><Download size={14} /></button></div></td>
                                                    </tr>
                                                    {/* Bridge: import/export with rclone, WinSCP, FileZilla, AWS CLI and
                                                        every other supported tool. One coherent row (import AND export)
                                                        replacing the old "Other Apps" row + duplicate "Import Any" button. */}
                                                    <tr>
                                                        <td className="px-4 py-3">
                                                            <div className="flex items-center gap-2.5">
                                                                <div className="w-8 h-8 rounded-lg bg-gray-100 dark:bg-gray-700 flex items-center justify-center shrink-0"><Boxes size={16} className="text-gray-500 dark:text-gray-400" /></div>
                                                                <div>
                                                                    <div className="font-medium text-gray-800 dark:text-gray-100">{t('settings.backupRowBridge')}</div>
                                                                    <div className="text-xs text-gray-500 dark:text-gray-400">{t('settings.backupRowBridgeDesc', { count: otherBridgeAppsCount })}</div>
                                                                </div>
                                                            </div>
                                                        </td>
                                                        <td className="px-3 py-3"><div className="flex flex-wrap gap-1">{BRIDGE_FORMAT_EXTENSIONS.map((ext) => (<code key={ext} className={backupFmtChip}>{ext}</code>))}</div></td>
                                                        <td className="px-4 py-3"><div className="flex items-center justify-center gap-2"><button onClick={() => openExportImport('bridge-import')} className={backupCellBtn} title={t('settings.bridgeImport')}><Upload size={14} /></button><button onClick={() => openExportImport('bridge-export')} className={backupCellBtn} title={t('settings.bridgeExport')}><Download size={14} /></button></div></td>
                                                    </tr>
                                                </tbody>
                                            </table>
                                        </div>
                                    </div>

                                    {/* F-012 W4: Repair multi-user data (proactive health + rebuild/re-key/restart) */}
                                    <RepairMultiUserPanel
                                        onImportClick={() => setKeystoreAction('import')}
                                        onRepaired={() => onServersChanged?.()}
                                    />

                                    {/* Vault Backup (reveal-inline from the Full Backup row) */}
                                    {keystoreAction !== null && (
                                    <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden" ref={keystorePanelRef} tabIndex={-1} role="region" aria-labelledby="aeroftp-keystore-backup-heading">
                                        <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                            <div className="flex items-center justify-between">
                                                <h4 id="aeroftp-keystore-backup-heading" className="font-medium flex items-center gap-2 text-sm">
                                                    <Key size={14} className="text-blue-500" />
                                                    {t('settings.keystoreBackup')}
                                                </h4>
                                                <div className="text-right">
                                                    <span className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-xs font-medium bg-blue-100 text-blue-700 dark:bg-blue-900/30 dark:text-blue-400">
                                                        <Key size={12} />
                                                        {t('settings.entriesInVault', {
                                                            count: vaultEntriesCount,
                                                        })}
                                                    </span>
                                                    {vaultCategories && <div className="text-[10px] text-gray-400 dark:text-gray-500 mt-1 leading-tight">{[vaultCategories.serverCredentials > 0 && `${vaultCategories.serverCredentials} credentials`, vaultCategories.aiKeys > 0 && `${vaultCategories.aiKeys} AI keys`, vaultCategories.oauthTokens > 0 && `${vaultCategories.oauthTokens} OAuth`, vaultCategories.configEntries > 0 && `${vaultCategories.configEntries} config`].filter(Boolean).join(' · ')}</div>}
                                                </div>
                                            </div>
                                        </div>
                                        <div className="p-4 space-y-4">
                                            {/* Keystore message */}
                                            {keystoreMessage && (() => {
                                                const cls = keystoreMessage.type === 'success'
                                                    ? 'bg-emerald-50 dark:bg-emerald-900/20 border-emerald-200 dark:border-emerald-800 text-emerald-600 dark:text-emerald-400'
                                                    : keystoreMessage.type === 'info'
                                                        ? 'bg-amber-50 dark:bg-amber-900/20 border-amber-200 dark:border-amber-800 text-amber-700 dark:text-amber-400'
                                                        : 'bg-red-50 dark:bg-red-900/20 border-red-200 dark:border-red-800 text-red-600 dark:text-red-400';
                                                const Icon = keystoreMessage.type === 'success'
                                                    ? CheckCircle2
                                                    : keystoreMessage.type === 'info'
                                                        ? AlertCircle
                                                        : AlertCircle;
                                                return (
                                                    <div className={`p-3 rounded-lg text-sm flex items-center gap-2 border ${cls}`}>
                                                        <Icon size={16} />
                                                        {keystoreMessage.text}
                                                    </div>
                                                );
                                            })()}

                                            {/* Export. Hidden while the user is in the
                                                middle of an import: the import flow
                                                renders its own password input below and
                                                shows error feedback in the shared banner
                                                above, so a tall Export block in between
                                                pushed the error off-screen and forced a
                                                scroll back up (issue #214 C3 pt.G+H). */}
                                            {!keystoreMetadata && (
                                            <div className="space-y-3">
                                                <div className="flex items-start gap-3">
                                                    <div className="w-10 h-10 rounded-lg bg-green-100 dark:bg-green-900/30 flex items-center justify-center shrink-0">
                                                        <Download size={20} className="text-green-600 dark:text-green-400" />
                                                    </div>
                                                    <div className="flex-1">
                                                        <div className="font-medium text-sm">{t('settings.exportKeystore')}</div>
                                                        <div className="text-xs text-gray-500 dark:text-gray-400 mt-0.5">{t('settings.exportKeystoreDesc')}</div>
                                                    </div>
                                                </div>
                                                <div className="flex gap-2">
                                                    <div className="relative flex-1">
                                                        <input type={showKeystoreExportPassword ? 'text' : 'password'} placeholder={t('settings.keystorePassword')} value={keystoreExportPassword} onChange={(e) => setKeystoreExportPassword(e.target.value)} className="w-full px-3 py-2 pr-10 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm" />
                                                        <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowKeystoreExportPassword(!showKeystoreExportPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600">
                                                            {showKeystoreExportPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                                        </button>
                                                    </div>
                                                    <div className="relative flex-1">
                                                        <input type={showKeystoreExportPassword ? 'text' : 'password'} placeholder={t('settings.confirmPassword')} value={keystoreExportConfirm} onChange={(e) => setKeystoreExportConfirm(e.target.value)} className="w-full px-3 py-2 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm" />
                                                    </div>
                                                </div>
                                                <PasswordMatchHint password={keystoreExportPassword} confirm={keystoreExportConfirm} />
                                                <PasswordStrengthBar password={keystoreExportPassword} />
                                                {/* F-012 W2: portability disclosure. Passphrase-less accounts only
                                                    open on another device if this build embeds a portable key;
                                                    setting an account password guarantees portability. */}
                                                <div className="flex items-start gap-2 rounded-md border border-blue-200 dark:border-blue-800 bg-blue-50 dark:bg-blue-900/20 p-3 text-xs text-blue-700 dark:text-blue-300">
                                                    <KeyRound size={14} className="mt-0.5 flex-shrink-0" />
                                                    <span>{t('settings.keystoreExportPortabilityHint')}</span>
                                                </div>
                                                <div className="flex flex-col gap-2 rounded-md border border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-900/40 p-3 text-xs">
                                                    <div className="text-gray-700 dark:text-gray-300 font-medium">
                                                        {t('settings.keystoreExportModeTitle')}
                                                    </div>
                                                    <label className="flex items-start gap-2 cursor-pointer">
                                                        <input
                                                            type="radio"
                                                            name="keystore-export-mode"
                                                            value="full"
                                                            checked={keystoreExportMode === 'full'}
                                                            onChange={() => setKeystoreExportMode('full')}
                                                            className="mt-0.5"
                                                        />
                                                        <div>
                                                            <div className="text-gray-800 dark:text-gray-200 font-medium">{t('settings.keystoreExportModeFull')}</div>
                                                            <div className="text-gray-500 dark:text-gray-400">{t('settings.keystoreExportModeFullDesc')}</div>
                                                        </div>
                                                    </label>
                                                    <label className="flex items-start gap-2 cursor-pointer">
                                                        <input
                                                            type="radio"
                                                            name="keystore-export-mode"
                                                            value="vault_only"
                                                            checked={keystoreExportMode === 'vault_only'}
                                                            onChange={() => setKeystoreExportMode('vault_only')}
                                                            className="mt-0.5"
                                                        />
                                                        <div>
                                                            <div className="text-gray-800 dark:text-gray-200 font-medium">{t('settings.keystoreExportModeVaultOnly')}</div>
                                                            <div className="text-gray-500 dark:text-gray-400">{t('settings.keystoreExportModeVaultOnlyDesc')}</div>
                                                        </div>
                                                    </label>
                                                </div>
                                                <button
                                                    onClick={async () => {
                                                        setKeystoreMessage(null);
                                                        if (keystoreExportPassword.length < 8) {
                                                            setKeystoreMessage({
                                                                type: 'error',
                                                                text: t('settings.passwordTooShort'),
                                                            });
                                                            return;
                                                        }
                                                        if (keystoreExportPassword !== keystoreExportConfirm) {
                                                            setKeystoreMessage({
                                                                type: 'error',
                                                                text: t('settings.passwordMismatch'),
                                                            });
                                                            return;
                                                        }
                                                        const filePath = await pickSave({
                                                            title: t('settings.exportKeystore'),
                                                            filters: [
                                                                {
                                                                    name: 'AeroFTP Keystore',
                                                                    extensions: ['aeroftp-keystore'],
                                                                },
                                                            ],
                                                            defaultPath: `aeroftp_keystore_${new Date().toISOString().slice(0, 10)}.aeroftp-keystore`,
                                                        });
                                                        if (!filePath) return;
                                                        setKeystoreExporting(true);
                                                        try {
                                                            const { collectLocalStorage } = await import('../utils/keystoreLocalStorage');
                                                            const restoredLocalStorage = keystoreExportMode === 'full'
                                                                ? await collectLocalStorage()
                                                                : undefined;
                                                            const result = await invoke<{
                                                                entriesCount: number;
                                                                categories?: {
                                                                    sqliteDbs?: number;
                                                                    files?: number;
                                                                    localStorageKeys?: number;
                                                                };
                                                            }>('export_keystore', {
                                                                password: keystoreExportPassword,
                                                                filePath,
                                                                mode: keystoreExportMode,
                                                                localStorage: restoredLocalStorage,
                                                            });
                                                            setKeystoreMessage({
                                                                type: 'success',
                                                                text: t('settings.keystoreExported', {
                                                                    count: String(result.entriesCount),
                                                                }),
                                                            });
                                                            setKeystoreExportPassword('');
                                                            setKeystoreExportConfirm('');
                                                        } catch (err) {
                                                            setKeystoreMessage({
                                                                type: 'error',
                                                                text: String(err),
                                                            });
                                                        } finally {
                                                            setKeystoreExporting(false);
                                                        }
                                                    }}
                                                    disabled={keystoreExporting || keystoreExportPassword.length < 8}
                                                    className="w-full px-4 py-2 bg-green-600 hover:bg-green-700 disabled:bg-green-400 text-white rounded-lg text-sm font-medium transition-colors flex items-center justify-center gap-2"
                                                >
                                                    {keystoreExporting ? (
                                                        <>
                                                            <svg className="animate-spin h-4 w-4" viewBox="0 0 24 24">
                                                                <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="4" fill="none" />
                                                                <path className="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z" />
                                                            </svg>
                                                            {t('common.loading')}
                                                        </>
                                                    ) : (
                                                        <>
                                                            <Download size={16} />
                                                            {t('settings.exportKeystore')}
                                                        </>
                                                    )}
                                                </button>
                                            </div>
                                            )}

                                            {/* Divider only when both sections are visible */}
                                            {!keystoreMetadata && (
                                            <div className="border-t border-gray-200 dark:border-gray-700" />
                                            )}

                                            {/* Import */}
                                            <div className="space-y-3">
                                                <div className="flex items-start gap-3">
                                                    <div className="w-10 h-10 rounded-lg bg-blue-100 dark:bg-blue-900/30 flex items-center justify-center shrink-0">
                                                        <Upload size={20} className="text-blue-600 dark:text-blue-400" />
                                                    </div>
                                                    <div className="flex-1">
                                                        <div className="font-medium text-sm">{t('settings.importKeystore')}</div>
                                                        <div className="text-xs text-gray-500 dark:text-gray-400 mt-0.5">{t('settings.importKeystoreDesc')}</div>
                                                    </div>
                                                </div>

                                                {/* Step 1: Select file and show metadata */}
                                                {!keystoreMetadata ? (
                                                    <button
                                                        onClick={async () => {
                                                            setKeystoreMessage(null);
                                                            const filePath = await pickFile({
                                                                title: t('settings.importKeystore'),
                                                                filters: [
                                                                    {
                                                                        name: 'AeroFTP Keystore',
                                                                        extensions: ['aeroftp-keystore'],
                                                                    },
                                                                ],
                                                                multiple: false,
                                                            });
                                                            if (!filePath) return;
                                                            // Dialog open() with multiple:false always returns string | null.
                                                            await loadKeystoreFromPath(filePath as string);
                                                        }}
                                                        className="w-full px-4 py-2 bg-blue-100 hover:bg-blue-200 dark:bg-blue-900/30 dark:hover:bg-blue-900/50 text-blue-700 dark:text-blue-400 rounded-lg text-sm font-medium transition-colors flex items-center justify-center gap-2"
                                                    >
                                                        <FolderOpen size={16} />
                                                        {t('settings.importKeystore')}
                                                    </button>
                                                ) : (
                                                    <div className="space-y-3">
                                                        {/* Metadata preview */}
                                                        <div className="p-3 bg-blue-50 dark:bg-blue-900/20 border border-blue-200 dark:border-blue-800 rounded-lg text-sm space-y-1.5">
                                                            <div className="flex items-center gap-2 text-blue-700 dark:text-blue-300 font-medium">
                                                                <Shield size={14} />
                                                                {t('settings.keystoreEntries', {
                                                                    count: keystoreMetadata.entriesCount,
                                                                })}
                                                            </div>
                                                            <div className="text-xs text-blue-600/70 dark:text-blue-400/70 space-y-0.5">
                                                                <div>AeroFTP {keystoreMetadata.aeroftpVersion}</div>
                                                                <div>{new Date(keystoreMetadata.exportDate).toLocaleString()}</div>
                                                                {keystoreMetadata.categories.serverCredentials > 0 && (
                                                                    <div>
                                                                        {t('settings.serverCredentialsCount', { count: keystoreMetadata.categories.serverCredentials })}
                                                                    </div>
                                                                )}
                                                                {keystoreMetadata.categories.serverProfiles > 0 && (
                                                                    <div>
                                                                        {t('settings.serverProfilesCount', { count: keystoreMetadata.categories.serverProfiles })}
                                                                    </div>
                                                                )}
                                                                {keystoreMetadata.categories.aiKeys > 0 && (
                                                                    <div>
                                                                        {t('settings.aiKeysCount', { count: keystoreMetadata.categories.aiKeys })}
                                                                    </div>
                                                                )}
                                                                {keystoreMetadata.categories.oauthTokens > 0 && (
                                                                    <div>
                                                                        {t('settings.oauthTokensCount', { count: keystoreMetadata.categories.oauthTokens })}
                                                                    </div>
                                                                )}
                                                                {keystoreMetadata.categories.configEntries > 0 && (
                                                                    <div>
                                                                        {t('settings.configEntriesCount', { count: keystoreMetadata.categories.configEntries })}
                                                                    </div>
                                                                )}
                                                            </div>
                                                        </div>

                                                        {/* Password input */}
                                                        <div className="relative">
                                                            <input type={showKeystoreImportPassword ? 'text' : 'password'} placeholder={t('settings.keystorePassword')} value={keystoreImportPassword} onChange={(e) => setKeystoreImportPassword(e.target.value)} className="w-full px-3 py-2 pr-10 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm" />
                                                            <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowKeystoreImportPassword(!showKeystoreImportPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600">
                                                                {showKeystoreImportPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                                            </button>
                                                        </div>

                                                        {/* Merge strategy */}
                                                        <div className="space-y-1.5">
                                                            <label className="block text-xs font-medium text-gray-600 dark:text-gray-400">{t('settings.mergeStrategy')}</label>
                                                            <div className="flex gap-3">
                                                                <label className="flex items-center gap-2 text-sm cursor-pointer">
                                                                    <input type="radio" name="keystoreMerge" checked={keystoreImportMerge === 'skip_existing'} onChange={() => setKeystoreImportMerge('skip_existing')} className="accent-blue-500" />
                                                                    {t('settings.skipExisting')}
                                                                </label>
                                                                <label className="flex items-center gap-2 text-sm cursor-pointer">
                                                                    <input type="radio" name="keystoreMerge" checked={keystoreImportMerge === 'overwrite'} onChange={() => setKeystoreImportMerge('overwrite')} className="accent-blue-500" />
                                                                    {t('settings.overwriteAll')}
                                                                </label>
                                                            </div>
                                                        </div>

                                                        {/* #347: per-profile preview of what the import changes */}
                                                        {keystorePreview ? (
                                                            <KeystoreImportPreview
                                                                preview={keystorePreview}
                                                                decisions={keystoreDecisions}
                                                                onDecide={(id, decision) => setKeystoreDecisions(prev => ({ ...prev, [id]: decision }))}
                                                            />
                                                        ) : (
                                                            <button
                                                                type="button"
                                                                disabled={keystorePreviewing || keystoreImporting || keystoreImportPassword.length < 8}
                                                                onClick={async () => {
                                                                    if (!keystoreImportFilePath) return;
                                                                    setKeystoreMessage(null);
                                                                    const gen = keystorePreviewGenRef.current;
                                                                    setKeystorePreviewing(true);
                                                                    try {
                                                                        const preview = await invoke<ProfilePreview>('preview_keystore_import', {
                                                                            password: keystoreImportPassword,
                                                                            filePath: keystoreImportFilePath,
                                                                            mergeStrategy: keystoreImportMerge,
                                                                        });
                                                                        if (gen !== keystorePreviewGenRef.current) return;
                                                                        setKeystorePreview(preview);
                                                                        setKeystoreDecisions(defaultDecisions(preview));
                                                                    } catch (err) {
                                                                        if (gen !== keystorePreviewGenRef.current) return;
                                                                        const errStr = String(err);
                                                                        setKeystoreMessage({
                                                                            type: 'error',
                                                                            text: errStr.includes('Invalid password') || errStr.includes('decrypt') ? t('settings.invalidPassword') : errStr,
                                                                        });
                                                                    } finally {
                                                                        if (gen === keystorePreviewGenRef.current) setKeystorePreviewing(false);
                                                                    }
                                                                }}
                                                                className="w-full px-4 py-2 border border-blue-300 dark:border-blue-700 text-blue-700 dark:text-blue-300 hover:bg-blue-50 dark:hover:bg-blue-900/20 disabled:opacity-50 rounded-lg text-sm font-medium transition-colors"
                                                            >
                                                                {keystorePreviewing ? t('settings.keystorePreviewLoading') : t('settings.keystorePreviewButton')}
                                                            </button>
                                                        )}

                                                        {/* Import progress bar (shown above buttons) */}
                                                        {keystoreImporting && keystoreImportProgress && (
                                                            <div className="space-y-1">
                                                                <div className="text-xs text-gray-500 dark:text-gray-400 text-center">{keystoreImportProgress.phase === 'decrypting' ? t('settings.decrypting') : `${t('settings.importing')} ${keystoreImportProgress.current}/${keystoreImportProgress.total}`}</div>
                                                                <div className="w-full bg-gray-200 dark:bg-gray-600 rounded-full h-1.5">
                                                                    <div
                                                                        className="bg-blue-500 rounded-full h-1.5 transition-all duration-150"
                                                                        style={{
                                                                            width: keystoreImportProgress.phase === 'decrypting' ? '0%' : `${Math.round((keystoreImportProgress.current / keystoreImportProgress.total) * 100)}%`,
                                                                        }}
                                                                    />
                                                                </div>
                                                            </div>
                                                        )}

                                                        {/* Import / Cancel buttons */}
                                                        <div className="flex gap-2">
                                                            <button
                                                                onClick={async () => {
                                                                    if (!keystoreImportFilePath) return;
                                                                    setKeystoreMessage(null);
                                                                    if (keystoreImportPassword.length < 8) {
                                                                        setKeystoreMessage({
                                                                            type: 'error',
                                                                            text: t('settings.passwordTooShort'),
                                                                        });
                                                                        return;
                                                                    }
                                                                    setKeystoreImporting(true);
                                                                    setKeystoreImportProgress(null);

                                                                    try {
                                                                        clearKeystoreImportProgressListener();
                                                                        keystoreImportProgressCleanupRef.current = createTauriListener<{
                                                                            phase: string;
                                                                            current: number;
                                                                            total: number;
                                                                        }>('keystore-import-progress', (event) => {
                                                                            setKeystoreImportProgress(event.payload);
                                                                        });
                                                                    } catch {
                                                                        /* listener setup failed, proceed without progress */
                                                                    }

                                                                    try {
                                                                        const result = await invoke<{
                                                                            imported: number;
                                                                            skipped: number;
                                                                            total: number;
                                                                            sqliteDbsRestored?: number;
                                                                            filesRestored?: number;
                                                                            localStorage?: Record<string, string>;
                                                                            // Audit 2026-05-11 C2: backend tells us when the
                                                                            // running process is holding stale connections to
                                                                            // SQLite DBs / plugin scripts that the import just
                                                                            // rewrote on disk. UI must prompt for a restart so
                                                                            // the imported state actually takes effect.
                                                                            requiresRestart?: boolean;
                                                                            // F-012: passphrase-less partitions re-keyed to this
                                                                            // machine, and any that stayed unreadable (backup from
                                                                            // another machine without a portable key).
                                                                            userPartitionsRekeyed?: number;
                                                                            userPartitionsUnreadable?: number;
                                                                            // Review of #980: the backup's partition was left
                                                                            // out, it cannot be read here.
                                                                            profilePartitionSkipped?: boolean;
                                                                            // F-012 W3: pre-import snapshot path of the local
                                                                            // user_partitions.db (makes the import reversible).
                                                                            userPartitionsBackupPath?: string;
                                                                            // #347: set when per-profile decisions were applied.
                                                                            profilesAfterDecisions?: number;
                                                                            // #347: the import succeeded, the decisions did not.
                                                                            profileDecisionsError?: string;
                                                                            sqliteDbsFailed?: string[];
                                                                            // Restored profiles whose security-relaxing options were put back to safe.
                                                                            securityReset?: { name: string; keys: string[] }[];
                                                                            securityResetFailed?: number;
                                                                            securityResetQuarantine?: string;
                                                                        }>('import_keystore', {
                                                                            password: keystoreImportPassword,
                                                                            filePath: keystoreImportFilePath,
                                                                            mergeStrategy: keystoreImportMerge,
                                                                            // Default: import every section the file carries.
                                                                            // A future "import dialog with section toggles"
                                                                            // will override these per user selection.
                                                                            importVault: true,
                                                                            importSqlite: true,
                                                                            importFiles: true,
                                                                            importLocalStorage: true,
                                                                            // #347: only when the user reviewed the changes;
                                                                            // otherwise the import behaves as it always did.
                                                                            profileDecisions: keystorePreview
                                                                                ? decisionsPayload(keystorePreview, keystoreDecisions, c =>
                                                                                    t('settings.keystoreCopyName', { name: c.backupName ?? c.id }))
                                                                                : undefined,
                                                                            profileFingerprint: keystorePreview?.fingerprint,
                                                                        });
                                                                        // Apply the localStorage map returned by the
                                                                        // backend. The backend deliberately stays out of
                                                                        // WebView storage so the keystore is OS-agnostic.
                                                                        let preferencesError: string | null = null;
                                                                        if (result.localStorage && Object.keys(result.localStorage).length > 0) {
                                                                            try {
                                                                                const { applyLocalStorage } = await import('../utils/keystoreLocalStorage');
                                                                                const restored = await applyLocalStorage(result.localStorage);
                                                                                if (restored.error) {
                                                                                    console.warn('Failed to apply restored localStorage:', restored.error);
                                                                                    preferencesError = restored.error;
                                                                                }
                                                                                // The import may have toggled OS-level
                                                                                // autostart through applyLocalStorage; pull
                                                                                // the new state back into the local toggle
                                                                                // so the UI reflects reality without
                                                                                // forcing the user to reopen Settings
                                                                                // (issue #214 C3 pt.E1).
                                                                                // A checkbox edit made during the read stays.
                                                                                if (portableMode === false) {
                                                                                    try {
                                                                                        const revision = autostartEditRevision.current;
                                                                                        const osWrites = autostartOsWriteCount.current;
                                                                                        const msix = isMsixInstall(installFormat);
                                                                                        const info = msix ? await storeStartupTaskState() : null;
                                                                                        // A packaged build never falls back to the
                                                                                        // autostart plugin when the StartupTask read
                                                                                        // fails: the toggle keeps its current value
                                                                                        // instead of showing a wrong one.
                                                                                        const known = msix && !!info && isKnownStartupTaskState(info.state);
                                                                                        const enabled = msix
                                                                                            ? known ? startupTaskEnabled(info!.state) : null
                                                                                            : await isAutostartEnabled().catch(() => null);
                                                                                        // A completed OS write since this read started invalidates the whole
                                                                                        // result: baseline, hint and checkbox stay at the saved values. The
                                                                                        // rest of the import handler must still run (vault count, modal,
                                                                                        // server list), so this is a plain conditional, never an early return.
                                                                                        if (autostartOsWriteCount.current === osWrites && enabled !== null) {
                                                                                            autostartAtOpen.current = enabled;
                                                                                            // The hint and the checkbox follow the edit revision only: a checkbox
                                                                                            // edit made during the read is newer.
                                                                                            if (autostartEditRevision.current === revision) {
                                                                                                autostartEditRevision.current++;
                                                                                                if (msix && known) setAutostartHintKey(startupTaskHintKey(info!.state));
                                                                                                setSettings(prev => ({ ...prev, launchOnStartup: enabled }));
                                                                                            }
                                                                                        } else if (autostartOsWriteCount.current === osWrites && enabled === null) {
                                                                                            // The refresh read is unavailable and no newer OS write completed
                                                                                            // during it: the baseline becomes unknown so a later save cannot
                                                                                            // skip the OS command against a stale saved value. The checkbox
                                                                                            // stays unchanged.
                                                                                            autostartAtOpen.current = null;
                                                                                        }
                                                                                    } catch {
                                                                                        /* plugin unavailable: ignore */
                                                                                    }
                                                                                }
                                                                            } catch (e) {
                                                                                console.warn('Failed to apply restored localStorage:', e);
                                                                                preferencesError = e instanceof Error ? e.message : String(e);
                                                                            }
                                                                        }
                                                                        setKeystoreMessage(keystoreImportSummary(result, preferencesError, t, { reviewed: !!keystorePreview }));
                                                                        // F-012 W1/W2: an unmissable modal for the cases that
                                                                        // matter (restart needed, cross-machine re-key/unreadable,
                                                                        // or a reversible snapshot was taken). The inline message
                                                                        // above stays as a persistent confirmation.
                                                                        const modalResult = keystoreImportModalResult(result);
                                                                        if (modalResult) {
                                                                            setKeystoreImportResult(modalResult);
                                                                        }

                                                                        // Re-query actual vault count + categories (not optimistic)
                                                                        try {
                                                                            const status = await invoke<{
                                                                                accounts_count: number;
                                                                                categories?: {
                                                                                    serverCredentials: number;
                                                                                    serverProfiles: number;
                                                                                    aiKeys: number;
                                                                                    oauthTokens: number;
                                                                                    configEntries: number;
                                                                                };
                                                                            }>('get_credential_store_status');
                                                                            setVaultEntriesCount(status.accounts_count);
                                                                            if (status.categories) setVaultCategories(status.categories);
                                                                        } catch {
                                                                            /* non-critical */
                                                                        }

                                                                        // The restore stored the list in the active account's partition itself, under
                                                                        // the list lock: a load before that would have lost what it left in the blob.
                                                                        try {
                                                                            const accountBefore = accountChangeGeneration();
                                                                            const restored = await reloadRestoredServerProfilesWithAccount();
                                                                            // A switch meanwhile brings its own re-read: this list is the previous account's.
                                                                            // List and account are stored as ONE snapshot, from the same read.
                                                                            if (accountChangeGeneration() === accountBefore) {
                                                                                setServers(restored.profiles);
                                                                                setServersAccountId(restored.userId ?? null);
                                                                            }
                                                                            onServersChanged?.();
                                                                        } catch (err) {
                                                                            logger.warn('Imported server profiles could not be read', err);
                                                                            // The databases that failed stay listed: this error is about something else.
                                                                            if (!result.sqliteDbsFailed?.length) setKeystoreImportResult(null);
                                                                            setKeystoreMessage({ type: 'error', text: String(err) });
                                                                            return;
                                                                        }

                                                                        // Reset import state
                                                                        setKeystoreMetadata(null);
                                                                        setKeystoreImportFilePath(null);
                                                                        setKeystoreImportPassword('');
                                                                    } catch (err) {
                                                                        const errStr = String(err);
                                                                        if (errStr.includes('Invalid password') || errStr.includes('decrypt')) {
                                                                            setKeystoreMessage({
                                                                                type: 'error',
                                                                                text: t('settings.invalidPassword'),
                                                                            });
                                                                        } else {
                                                                            setKeystoreMessage({
                                                                                type: 'error',
                                                                                text: errStr,
                                                                            });
                                                                        }
                                                                    } finally {
                                                                        clearKeystoreImportProgressListener();
                                                                        setKeystoreImporting(false);
                                                                        setKeystoreImportProgress(null);
                                                                    }
                                                                }}
                                                                disabled={keystoreImporting || keystorePreviewing || keystoreImportPassword.length < 8}
                                                                className="flex-1 px-4 py-2 bg-blue-600 hover:bg-blue-700 disabled:bg-blue-400 text-white rounded-lg text-sm font-medium transition-colors flex items-center justify-center gap-2"
                                                            >
                                                                {keystoreImporting ? (
                                                                    <>
                                                                        <svg className="animate-spin h-4 w-4" viewBox="0 0 24 24">
                                                                            <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="4" fill="none" />
                                                                            <path className="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z" />
                                                                        </svg>
                                                                        {t('settings.importing')}
                                                                    </>
                                                                ) : (
                                                                    <>
                                                                        <Upload size={16} />
                                                                        {t('settings.importKeystore')}
                                                                    </>
                                                                )}
                                                            </button>
                                                            <button
                                                                onClick={() => {
                                                                    setKeystoreMetadata(null);
                                                                    setKeystoreImportFilePath(null);
                                                                    setKeystoreImportPassword('');
                                                                    setKeystoreMessage(null);
                                                                }}
                                                                className="px-4 py-2 bg-gray-100 hover:bg-gray-200 dark:bg-gray-700 dark:hover:bg-gray-600 text-gray-700 dark:text-gray-300 rounded-lg text-sm font-medium transition-colors"
                                                            >
                                                                {t('common.cancel')}
                                                            </button>
                                                        </div>
                                                    </div>
                                                )}
                                            </div>
                                        </div>
                                    </div>
                                    )}
                                </div>
                            )}

                            {activeTab === 'privacy' && (
                                <div className="space-y-6">
                                    <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.privacy')}</h3>

                                    <div className="space-y-6">
                                        <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-4">
                                            <div className="flex items-start gap-3">
                                                <div className="p-2 bg-blue-100 dark:bg-blue-900/30 text-blue-600 dark:text-blue-400 rounded-lg">
                                                    <Shield size={24} />
                                                </div>
                                                <div>
                                                    <h4 className="font-medium text-base">{t('settings.privacyDesc')}</h4>
                                                    <p className="text-sm text-gray-500 mt-1">{t('settings.privacyRespect')}</p>
                                                </div>
                                            </div>
                                        </div>

                                        <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                            <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                                <h4 className="font-medium flex items-center gap-2 text-sm">
                                                    <Key size={14} className="text-gray-500" />
                                                    {t('settings.securityTitle')}
                                                </h4>
                                            </div>
                                            <div className="p-4 space-y-3">
                                                <div className="flex items-start gap-3">
                                                    <div className="w-5 h-5 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                        <svg className="w-3 h-3 text-green-600 dark:text-green-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                            <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                        </svg>
                                                    </div>
                                                    <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityLocal')}</span>
                                                </div>
                                                <div className="flex items-start gap-3">
                                                    <div className="w-5 h-5 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                        <svg className="w-3 h-3 text-green-600 dark:text-green-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                            <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                        </svg>
                                                    </div>
                                                    <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityOAuth')}</span>
                                                </div>
                                                <div className="flex items-start gap-3">
                                                    <div className="w-5 h-5 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                        <svg className="w-3 h-3 text-green-600 dark:text-green-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                            <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                        </svg>
                                                    </div>
                                                    <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityNoSend')}</span>
                                                </div>
                                                <div className="flex items-start gap-3">
                                                    <div className="w-5 h-5 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center shrink-0 mt-0.5">
                                                        <svg className="w-3 h-3 text-green-600 dark:text-green-400" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                                            <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={3} d="M5 13l4 4L19 7" />
                                                        </svg>
                                                    </div>
                                                    <span className="text-sm text-gray-600 dark:text-gray-300">{t('settings.securityTLS')}</span>
                                                </div>
                                            </div>
                                        </div>

                                        <div className="border border-gray-200 dark:border-gray-700 rounded-lg overflow-hidden">
                                            <div className="bg-gray-50 dark:bg-gray-700/50 px-4 py-2 border-b border-gray-200 dark:border-gray-700">
                                                <h4 className="font-medium flex items-center gap-2 text-sm">
                                                    <Lock size={14} className="text-gray-500" />
                                                    {t('settings.encryptionPrivacyTitle')}
                                                </h4>
                                            </div>
                                            <div className="p-4 space-y-2">
                                                <Checkbox
                                                    checked={settings.warnSameNameEncrypted}
                                                    onChange={(v) => updateSetting('warnSameNameEncrypted', v)}
                                                    label={<span className="text-sm">{t('settings.warnSameNameEncrypted')}</span>}
                                                />
                                                <p className="text-xs text-gray-500 ml-7">{t('settings.warnSameNameEncryptedDesc')}</p>
                                            </div>
                                        </div>
                                    </div>
                                </div>
                            )}
                        </div>
                    </div>

                    {/* Footer */}
                    <div className="flex items-center justify-end gap-3 p-4 border-t border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-800/50">
                        <button onClick={onClose} className="px-4 py-2 text-sm hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg transition-colors">
                            {t('common.cancel')}
                        </button>
                        <button onClick={handleSave} disabled={(!hasChanges && saveState === 'idle') || saveState === 'saving'} className={`px-4 py-2 text-sm rounded-lg transition-all duration-300 flex items-center gap-2 min-w-[140px] justify-center ${saveState === 'saving' ? 'bg-blue-500 text-white' : saveState === 'saved' ? 'bg-emerald-500 text-white' : hasChanges ? 'bg-blue-500 hover:bg-blue-600 text-white' : 'bg-gray-200 dark:bg-gray-700 text-gray-500 cursor-not-allowed'}`}>
                            {saveState === 'saving' ? (
                                <>
                                    <svg className="w-4 h-4 animate-spin" viewBox="0 0 24 24" fill="none">
                                        <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="3" />
                                        <path className="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z" />
                                    </svg>
                                    {t('settings.saving')}
                                </>
                            ) : saveState === 'saved' ? (
                                <>
                                    <svg className="w-4 h-4" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                        <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2.5} d="M5 13l4 4L19 7" />
                                    </svg>
                                    {t('settings.saved')}
                                </>
                            ) : (
                                t('settings.saveChanges')
                            )}
                        </button>
                    </div>
                </div>
            </div>

            {/* Export/Import Dialog */}
            {showExportImport && (
                <ExportImportDialog
                    servers={servers}
                    accountId={serversAccountId}
                    initialMode={exportImportInitialMode}
                    onImport={async (newServers, expectedUserId, removeKeys) => {
                        // The dialog closes itself (onClose) after its result.
                        const accountBefore = accountChangeGeneration();
                        const updated = await appendImportedProfiles(newServers, expectedUserId, removeKeys);
                        // A switch meanwhile brings its own re-read: this list is the previous account's.
                        // List and account update together, in one update; an unknown
                        // account (undefined) retains the current id.
                        if (accountChangeGeneration() === accountBefore) {
                            setServers(updated);
                            if (expectedUserId !== undefined) setServersAccountId(expectedUserId ?? null);
                        }
                        onServersChanged?.();
                    }}
                    onProfilesStored={() => {
                        // Re-read list AND account from one scoped read, so the pair
                        // is coherent; if the read fails the account is unknown and
                        // the current pair is retained.
                        const accountBefore = accountChangeGeneration();
                        void loadSavedServerProfilesWithAccount().then(read => {
                            if (accountChangeGeneration() !== accountBefore) return;
                            setServers(read.profiles);
                            setServersAccountId(read.userId ?? null);
                        }).catch(() => { /* account unknown: retain the current list and account */ });
                        void refreshStoredOAuthApps();
                        onServersChanged?.();
                    }}
                    onClose={() => { setShowExportImport(false); setExportImportInitialMode(undefined); }}
                />
            )}

            {/* F-012 W1/W2: post-import summary (restart prompt + cross-machine warning) */}
            {keystoreImportResult && (
                <KeystoreImportResultModal
                    result={keystoreImportResult}
                    onClose={() => setKeystoreImportResult(null)}
                />
            )}
        </>
    );
};

export default SettingsPanel;
