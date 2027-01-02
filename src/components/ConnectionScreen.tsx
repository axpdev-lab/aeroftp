// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * ConnectionScreen Component
 * Initial connection form with Quick Connect and Saved Servers
 */

import { presetConnectionOptions, connectionProfileDefaults } from '../providers/connectionManifest';
import React, { useState, useCallback, useEffect, useRef, useMemo, useId, useLayoutEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { connectionSecurity } from '../utils/connectionSecurity';
import { countedOAuthLogin, oauthLoginKey } from '../utils/oauthLogins';
import { latestSettledBackendSwapToken, swapBackend } from '../hooks/useOAuth2';
import { ProtonModeSwitchDialog } from './ProtonModeSwitchDialog';
import { protonModeOf, runProtonModeSwitch, type ProtonSwitchPlan } from '../utils/protonModeSwitch';
import { pickFile, pickSave } from '../utils/pickPath';
import { gitlabInstanceOf, gitlabOptionsForServer, namesSelfHostedGitLab } from '../utils/gitlabWeb';
import { FolderOpen, ChevronDown, Save, Copy, Cloud, Check, Settings, Clock, Folder, X, Lock, Eye, EyeOff, ExternalLink, Shield, ShieldCheck, HandHeart, KeyRound, Loader2, Image, Info, Pencil, Link2, ArrowRightLeft, RefreshCw, Usb } from 'lucide-react';
import { ConnectionParams, ProviderType, ProviderOptions, DeviceFingerprint, isOAuthProvider, isAeroCloudProvider, isFourSharedProvider, isNativeApiProtocol, isSshProtocol, providerServesQuota, providerSupportsCryptOverlay, ServerProfile, telnyxFormCredentials } from '../types';
import type { CryptSecretForm } from '../types';
import { cryptSecretForms, hydratedSecretForms, secretFormsHalfRecorded } from '../utils/cryptSecretForm';
import { expandUsernameInPath, hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED } from '../utils/usernameTemplate';
import { CryptSecretFormChoice } from './CryptSecretFormChoice';
import type { MtpDeviceInfo } from '../types/aerofile';
import { deviceFingerprintFromMtpInfo, matchLiveDevice } from '../utils/mtpFingerprint';
import { listMtpDevices } from '../utils/mtpListDevices';
import { PROVIDER_LOGOS } from './ProviderLogos';
import { hasPresetLogoRestriction, resolveProfileIconKey } from './profileIconKey';
import { PasswordStrengthBar } from './vault/PasswordStrengthBar';
import { PasswordMatchHint } from './common/PasswordMatchHint';
import { useTranslation } from '../i18n';
import { ProtocolSelector, ProtocolFields, getDefaultPort } from './ProtocolSelector';
import { UnstableProviderNotice } from './UnstableProviderNotice';
import { ProviderModeTabs } from './ProviderModeTabs';
import { CollapsibleSetupBox } from './CollapsibleSetupBox';
import { AeroShareHandshakeBody } from './AeroShare/AeroShareHandshakeBody';
import { TotpCodeInput } from './TotpCodeInput';
import { StoredTotpSecretDisclosure } from './StoredTotpSecretDisclosure';
import { InlinePasswordGenerator } from './common/InlinePasswordGenerator';
import { ManualStorageField } from './common/ManualStorageField';
import { DiscoverableTargetField, type ConnectionTarget } from './common/DiscoverableTargetField';
import { discoveryRequestParams, discoveryRequestResetKey, type DiscoveryEditContext, type DiscoveryProtocol } from './common/discoveryRequest';
import { findActiveMode, findActiveModeGroup, modeGroupProviderIds, modeLabel, resolveModeHeader, resolveModeSwitchCredentials } from './providerModeGroups';
import { getDiscoverCardDescription } from './IntroHub/discoverData';
import type { FormDraft } from './IntroHub/formDraft';
import type { GuardKind } from '../hooks/useGuardedClose';
import { loadModeCredentials, storeModeCredentials, deleteModeCredentials, type ModeCredentialMap } from '../utils/modeCredentialStore';
import { openUrl } from '../utils/openUrl';
import { safePickerStartDir } from '../utils/safePickerDir';
import { isValidOverlayScope, loginRelativeForm, normalizeOverlayAnchor, resolveOverlayScope } from '../utils/overlayScope';
import { overlayEditDiffers } from '../utils/overlayEditDiff';
import { DefaultSaltDisclosure } from './common/DefaultSaltDisclosure';
import { CopyLinkButton } from './common/CopyLinkButton';
import { ResetEndpointLink } from './common/ResetEndpointLink';
import { CopySecretButton } from './common/CopySecretButton';
import { CopyableFormFields } from './common/CopyableFormFields';
import { loadFourSharedCredentials } from '../utils/fourSharedCredentials';
import { OAuthConnect } from './OAuthConnect';
import { AlertDialog } from './Dialogs';
import { IconPickerDialog } from './IconPickerDialog';
import { optionsAcrossSshSwitch, presetFitsProtocol, storedPresetForSave, SWITCHABLE_PROTOCOLS } from '../utils/protocolSwitch';
import { getProviderById, resolveS3Endpoint, s3OptionsForEdit, presetDefaultS3Region, s3PresetCredentialLabel, ProviderConfig } from '../providers';
import { asksCleartextConsent } from '../utils/cleartextConsent';
import { useCleartextConsent } from '../hooks/useCleartextConsent';
import { isBlompAuthUrl, swiftOptionsForAuthUrl, swiftServerOrPresetDefault } from './swiftAuthUrl';
import { credentialShapePresetId } from './credentialShapePreset';
import { getProviderDocsUrl, getProviderGuideUrl, PROVIDER_DOCS_INDEX } from '../providers/docsLinks';
import { resolvePresetText } from '../providers/presetText';
import { supportedServerVersion } from '../providers/serverVersions';
import { fieldPatternIssue } from '../providers/fieldValidation';
import { getMegaConnectionMode, normalizeMegaOptions } from '../utils/providerConnectionMeta';
import { canonicalOptionsForEdit } from '../utils/profileSecurity';
import { createProfileCredentialJournal, type ProfileCredentialJournal, type ProfileCredentialWriter } from '../utils/profileCredentialJournal';
import { loadSavedServerProfiles, readSavedServerProfilesForWrite, revertConvertedProfile, storeSavedServerProfiles, type SavedProfilesRead } from '../utils/serverProfileStore';
import { carryFavoriteServer } from '../utils/favoriteServers';
import { carryServerGroups } from '../utils/serverGroups';
import { legacyPuterProfileForEdit } from '../utils/puterProfile';
import { warnIfSavedByOtherAccount } from '../utils/crossUserDedupWarning';
import { useActivityLog } from '../hooks/useActivityLog';
import { logger } from '../utils/logger';
import { Checkbox } from './ui/Checkbox';
import { FILEN_BRIDGE_MAX_LENGTH, FILEN_BRIDGE_REJECTED_CHARACTERS, FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS, FILEN_S3_REJECTED_CHARACTERS, filenBridgeCredentialError } from '../utils/passwordForge';
import { isFilenDesktopBridge as isFilenDesktopBridgeProvider } from '../utils/filenDesktopBridge';
import { isProtonNative, useProtonNativeAvailable } from '../utils/protonNative';
import { useProtonSignIn } from '../hooks/useProtonSignIn';
import { protocolDisplayName } from '../utils/protocolDisplayName';
import { dosyaWorkspace, withDosyaWorkspace } from '../utils/storageDedup';
import { webdavConnectUrl } from '../utils/legacyStartFolder';

const PROTOCOL_COLORS: Record<string, string> = {
    ftp: 'from-blue-500 to-cyan-400',
    ftps: 'from-green-500 to-emerald-400',
    sftp: 'from-purple-500 to-violet-400',
    scp: 'from-purple-500 to-violet-400',
    webdav: 'from-orange-500 to-amber-400',
    s3: 'from-amber-500 to-yellow-400',
    aerocloud: 'from-sky-400 to-blue-500',
    googledrive: 'from-red-500 to-red-400',
    googlephotos: 'from-amber-500 to-amber-400',
    dropbox: 'from-blue-600 to-blue-400',
    onedrive: 'from-sky-500 to-sky-400',
    mega: 'from-red-600 to-red-500',
    box: 'from-blue-500 to-blue-600',
    pcloud: 'from-sky-500 to-cyan-400',
    azure: 'from-blue-600 to-indigo-500',
    filen: 'from-emerald-500 to-green-400',
    opendrive: 'from-cyan-500 to-sky-400',
    immich: 'from-indigo-500 to-violet-400',
    twake: 'from-sky-500 to-indigo-400',
    dosya: 'from-green-600 to-emerald-400',
};

// AeroCloud config interface (matching Rust struct)
interface AeroCloudConfig {
    enabled: boolean;
    cloud_name: string;
    local_folder: string;
    remote_folder: string;
    server_profile: string;
    sync_interval_secs: number;
    sync_on_change: boolean;
    sync_on_startup: boolean;
    last_sync: string | null;
}

interface QuickConnectDirs {
    remoteDir: string;
    localDir: string;
}

interface ConnectionScreenProps {
    active?: boolean; // Inactive IntroHub tabs retain their drafts, with overlays hidden.
    connectionParams: ConnectionParams;
    quickConnectDirs: QuickConnectDirs;
    loading: boolean;
    onConnectionParamsChange: (params: ConnectionParams) => void;
    onQuickConnectDirsChange: (dirs: QuickConnectDirs) => void;
    onConnect: (overrideParams?: ConnectionParams) => void;
    onOpenCloudPanel?: () => void;
    serversRefreshKey?: number;  // Change this to force refresh of saved servers list
    editingProfile?: ServerProfile;  // IntroHub: auto-enter edit mode on mount for this profile
    onFormSaved?: () => void;  // IntroHub: callback after save/edit completes (to close form tab)
    draft?: FormDraft;  // IntroHub: told the form's values, so closing the tab can warn about unsaved ones
    onEditSessionEnd?: () => void;  // IntroHub: the form left edit mode, so Edit must not reuse its tab
    onTabLabelChange?: (label: string) => void;  // IntroHub: update tab label when connection name changes
}

// --- FourSharedConnect: OAuth 1.0 authentication for 4shared ---
interface FourSharedConnectProps {
    /** Whether a consumer key or secret was typed and is not stored yet. */
    onFieldsEdited?: (edited: boolean) => void;
    rightColumn: React.ReactNode;
    onConnected: (displayName: string) => void | Promise<void>;
    /** The sign-in cannot start: it would swap the backend for a connect the form then refuses. */
    disabled?: boolean;
    /** This attempt's own token key: the id the profile is saved under (the
     *  one edited, or the one a new profile will take). The sign-in writes the
     *  token there and the connect reads it there, so another form's sign-in
     *  cannot replace it while this connect waits. */
    tokenProfileId: string;
}

const FourSharedConnect: React.FC<FourSharedConnectProps> = ({ rightColumn, onConnected, disabled, tokenProfileId, onFieldsEdited }) => {
    const t = useTranslation();
    const [hasExistingTokens, setHasExistingTokens] = useState(false);
    const [isChecking, setIsChecking] = useState(true);
    const [isAuthenticating, setIsAuthenticating] = useState(false);
    const [isConnecting, setIsConnecting] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [consumerKey, setConsumerKey] = useState('');
    const [consumerSecret, setConsumerSecret] = useState('');
    const credentialEdits = useRef({ key: false, secret: false });
    const [stored, setStored] = useState({ key: '', secret: '' });
    const edited = consumerKey !== stored.key || consumerSecret !== stored.secret;
    useEffect(() => { onFieldsEdited?.(edited); }, [edited, onFieldsEdited]);
    useEffect(() => () => onFieldsEdited?.(false), [onFieldsEdited]);
    const [wantsNewAccount, setWantsNewAccount] = useState(false);
    const [showSecret, setShowSecret] = useState(false);
    const ProviderLogo = PROVIDER_LOGOS.fourshared;

    // This component owns authentication only. Profile metadata belongs to the
    // shared right column, so edit hydration and tab drafts have one source.
    // The sign-in this form would use is the one stored under its own key
    // (`tokenProfileId`): checked again whenever that key changes.
    useEffect(() => {
        let cancelled = false;
        setIsChecking(true);
        void (async () => {
            try {
                const [credentials, tokens] = await Promise.allSettled([
                    loadFourSharedCredentials(),
                    invoke<boolean>('fourshared_has_tokens', { profileId: tokenProfileId }).catch(() => false),
                ]);
                if (cancelled) return;
                setHasExistingTokens(tokens.status === 'fulfilled' && !!tokens.value);
                if (credentials.status === 'fulfilled') {
                    setStored({ key: credentials.value.consumerKey, secret: credentials.value.consumerSecret });
                    if (!credentialEdits.current.key) setConsumerKey(credentials.value.consumerKey);
                    if (!credentialEdits.current.secret) setConsumerSecret(credentials.value.consumerSecret);
                } else {
                    setError(t('connection.oauthKeysReadFailed', { provider: '4shared', error: String(credentials.reason) }));
                }
            } catch (err) {
                if (!cancelled) setError(t('connection.oauthKeysReadFailed', { provider: '4shared', error: String(err) }));
            } finally {
                if (!cancelled) setIsChecking(false);
            }
        })();
        return () => { cancelled = true; };
    }, [tokenProfileId]);

    const handleConnect = async () => {
        if (disabled) return;
        if (!consumerKey || !consumerSecret) return;
        setIsConnecting(true);
        setError(null);
        try {
            const result = await swapBackend(() => invoke<{ display_name: string; account_email: string | null }>('fourshared_connect', {
                params: { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: tokenProfileId },
            }));
            await onConnected(result.display_name || '4shared');
        } catch (err) {
            setError(String(err));
        } finally {
            setIsConnecting(false);
        }
    };

    const handleSignIn = async () => {
        if (disabled || !consumerKey || !consumerSecret) return;
        setIsAuthenticating(true);
        setError(null);
        try {
            // One call: an import or another window must not see half of the pair.
            await invoke('store_oauth_app', { provider: 'fourshared', clientId: consumerKey, clientSecret: consumerSecret });
            setStored({ key: consumerKey, secret: consumerSecret });
            await countedOAuthLogin(oauthLoginKey('fourshared', tokenProfileId), () => invoke<string>('fourshared_full_auth', { params: { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: tokenProfileId } }));
            setHasExistingTokens(true);
            setWantsNewAccount(false);
            await handleConnect();
        } catch (err) {
            setError(String(err));
        } finally {
            setIsAuthenticating(false);
        }
    };

    const handleLogout = async () => {
        try {
            await invoke('fourshared_logout', { profileId: tokenProfileId });
            setHasExistingTokens(false);
            setWantsNewAccount(false);
        } catch (err) {
            setError(String(err));
        }
    };

    const useExistingAccount = hasExistingTokens && !wantsNewAccount;
    const busy = isChecking || isAuthenticating || isConnecting;
    return (
        <div className="grid grid-cols-1 md:grid-cols-2 gap-6">
            <div className="p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-4">
                <div className="flex items-center justify-between gap-2">
                    <h4 className="font-medium text-sm">{t('connection.fourshared.oauth1Credentials')}</h4>
                    <span className="inline-flex items-center shrink-0">
                        <button type="button" onClick={() => openUrl('https://www.4shared.com/developer/docs/app/')} className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                            {t('settings.getCredentials')} <ExternalLink size={12} />
                        </button>
                        <CopyLinkButton url="https://www.4shared.com/developer/docs/app/" size={12} />
                    </span>
                </div>
                <p className="text-xs text-gray-500 dark:text-gray-400">{t('connection.fourshared.createAppInstructions')}</p>
                <div>
                    <label className="block text-xs font-medium mb-1">{t('settings.consumerKey')}</label>
                    <input type="text" value={consumerKey} onChange={event => { credentialEdits.current.key = true; setConsumerKey(event.target.value); }} placeholder={t('connection.fourshared.enterConsumerKey')} className="w-full px-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                </div>
                <div>
                    <label className="block text-xs font-medium mb-1">{t('settings.consumerSecret')}</label>
                    <div className="relative">
                        <input type={showSecret ? 'text' : 'password'} value={consumerSecret} onChange={event => { credentialEdits.current.secret = true; setConsumerSecret(event.target.value); }} placeholder={t('connection.fourshared.enterConsumerSecret')} className="w-full px-3 py-2 pr-10 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600" />
                        <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowSecret(!showSecret)} className="absolute right-2 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                            {showSecret ? <EyeOff size={16} /> : <Eye size={16} />}
                        </button>
                    </div>
                </div>
                {useExistingAccount && (
                    <p className="text-xs text-green-600 dark:text-green-400 flex items-center gap-1.5"><Check size={14} />{t('connection.fourshared.previouslyAuthenticated')}</p>
                )}
                <button type="button" onClick={useExistingAccount ? handleConnect : handleSignIn} disabled={disabled || busy || !consumerKey || !consumerSecret} className="w-full py-3 px-4 rounded-lg text-white font-medium flex items-center justify-center gap-2 transition-colors bg-blue-500 hover:bg-blue-600 disabled:opacity-50 disabled:cursor-not-allowed">
                    {busy ? (
                        <><Loader2 size={20} className="animate-spin" />{t(isAuthenticating ? 'connection.authenticating' : 'connection.connecting')}</>
                    ) : (
                        <><ProviderLogo size={20} />{t(useExistingAccount ? 'connection.fourshared.connectTo4shared' : 'connection.fourshared.signInWith4shared')}</>
                    )}
                </button>
                {useExistingAccount && (
                    <div className="flex gap-2">
                        <button type="button" onClick={() => setWantsNewAccount(true)} disabled={busy} className="flex-1 py-2 px-3 text-sm text-gray-600 dark:text-gray-400 border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-100 dark:hover:bg-gray-700 disabled:opacity-50">
                            {t('connection.fourshared.useDifferentAccount')}
                        </button>
                        <button type="button" onClick={handleLogout} disabled={busy} title={t('connection.fourshared.disconnectAccount')} className="py-2 px-3 text-sm text-red-500 border border-red-300 dark:border-red-600/50 rounded-lg hover:bg-red-50 dark:hover:bg-red-900/20 disabled:opacity-50"><X size={14} /></button>
                    </div>
                )}
                {wantsNewAccount && hasExistingTokens && (
                    <button type="button" onClick={() => setWantsNewAccount(false)} disabled={busy} className="w-full py-2 text-sm text-blue-500 hover:text-blue-600 disabled:opacity-50">&larr; {t('connection.fourshared.backToExistingAccount')}</button>
                )}
                {error && <div className="p-3 bg-red-100 dark:bg-red-900/30 border border-red-300 dark:border-red-700 rounded-lg"><span className="text-sm text-red-700 dark:text-red-300">{error}</span></div>}
            </div>
            {rightColumn}
        </div>
    );
};

/** Whether converting a mode with a password field left empty would drop the
 *  login. Follows `resolveModeSwitchCredentials` (only non-shared groups have
 *  their own credential) and the forms that need no password: OAuth, Proton
 *  (sign-in or external CLI), shared groups, the MEGAcmd WebDAV bridge and an
 *  SFTP mode that signs in with a private key. */
export const modeConvertNeedsPassword = (
    protocol: ProviderType | undefined,
    providerId: string | undefined,
    password: string | undefined,
    privateKeyPath?: string,
): boolean => {
    if (protocol === 'sftp' && privateKeyPath) return false;
    if (password || !protocol || isOAuthProvider(protocol) || protocol === 'proton') return false;
    if (protocol === 'webdav' && providerId === 'megacmd-webdav') return false;
    const group = findActiveModeGroup(providerId, protocol);
    return !!group && !group.sharedCredentials;
};

/** A workspace id or name that fits `<workspace>` in
 *  `https://api.dosya.dev/webdav/<workspace>/All/` as one URL segment. */
const dosyaWebdavUrlForWorkspace = (workspace: string | undefined): string | undefined => {
    const ws = (workspace || '').trim();
    if (!ws || ws === '.' || ws === '..' || /[\s\\/%?#]/.test(ws)) return undefined;
    return `https://api.dosya.dev/webdav/${ws}/All/`;
};

/** The workspace of a `https://api.dosya.dev/webdav/<workspace>/All/` URL, when it has exactly that shape. */
const dosyaWorkspaceFromWebdavUrl = (url: string): string | undefined => {
    const match = /^https:\/\/api\.dosya\.dev\/webdav\/([^/?#]+)\/All\/?$/.exec((url || '').trim());
    return match && dosyaWebdavUrlForWorkspace(match[1]) ? match[1] : undefined;
};

/** The workspace id another mode takes from a Dosya WebDAV connection that
 *  opens in `start`: `undefined` when its address names no workspace, `null`
 *  when it names one without its id. WebDAV also accepts the name, the other
 *  modes do not, and a profile left without its workspace opens the only one
 *  its new key reaches. The address is the one the connect opens: an rclone
 *  import saves its path apart, as `basePath`. Mirrors the CLI's
 *  `dosya_workspace_from_webdav`. */
const dosyaWorkspaceFromWebdav = (params: ConnectionParams, start: string): string | null | undefined => {
    const url = webdavConnectUrl({ ...params, protocol: 'webdav' }) ?? '';
    const workspace = dosyaWorkspaceFromWebdavUrl(url);
    if (workspace && /^ws_[A-Za-z0-9_-]+$/.test(workspace)) return workspace;
    const namesNone = /^(https?:\/\/[^/]*(\/webdav(\/mount)?)?\/?)?$/.test(url) && /^\/*$/.test(start);
    return namesNone ? undefined : null;
};

export const ConnectionScreen: React.FC<ConnectionScreenProps> = ({
    active = true,
    connectionParams,
    quickConnectDirs,
    loading,
    onConnectionParamsChange: setFormParams,
    onQuickConnectDirsChange,
    onConnect,
    onOpenCloudPanel,
    serversRefreshKey = 0,
    editingProfile,
    onFormSaved,
    onEditSessionEnd,
    onTabLabelChange,
    draft,
}) => {
    const t = useTranslation();
    const { log: logActivity } = useActivityLog();
    const protocol = connectionParams.protocol; // Can be undefined
    // A field writes with the first, another connection comes in with the second.
    const { edit: onConnectionParamsChange, load: loadConnectionParams } = useCleartextConsent(connectionParams, setFormParams);
    const swiftAuthUrlId = useId();
    // AeroShare friend (protocol "peer"): editing one must NOT show the FTP
    // credential layout. The identity (AeroFTP-ID) + drive binding are fixed by
    // the handshake; the only editable attribute is the friend's display name.
    // So we relabel Server -> AeroFTP-ID (read-only), Username -> friend name,
    // and hide Port / Password / Remote Path / storage fields below.
    const isPeer = protocol === 'peer';
    // Portable MTP device profile (APPENDIX-DEVICE-PROFILES Phase 2): no host/password;
    // detect attached devices, pick one, store deviceFingerprint + default paths.
    const isMtp = protocol === 'mtp';

    // The saved profile this form is bound to (connected from the list or being
    // edited): its id lets bucket discovery resolve the vaulted STS session
    // token under the captured account instead of seeing only an inline token.
    const discoveryEditContext = (): DiscoveryEditContext | undefined => {
        const editId = connectionParams.savedServerId ?? editingProfileId ?? undefined;
        if (!editId) return undefined;
        const profile =
            savedProfiles.find((s) => s.id === editId) ??
            (editingProfile?.id === editId ? editingProfile : undefined);
        return { profileId: editId, hasStoredSessionToken: profile?.hasStoredSessionToken };
    };

    const discoverConnectionTargets = (targetProtocol: DiscoveryProtocol) =>
        invoke<ConnectionTarget[]>('provider_discover_targets', {
            params: discoveryRequestParams(targetProtocol, connectionParams, discoveryEditContext()),
        });

    // Connections are always saved (the legacy "Save this connection" checkbox
    // was removed: the user can still delete a profile from the list afterwards).
    const [saveConnection, setSaveConnection] = useState(true);
    const [connectionName, setConnectionName] = useState('');
    // Stable ref for onTabLabelChange to avoid re-render loops from unstable arrow functions
    const onTabLabelChangeRef = useRef(onTabLabelChange);
    useLayoutEffect(() => { onTabLabelChangeRef.current = onTabLabelChange; }, [onTabLabelChange]);
    // Notify IntroHub when the user types a connection name (or clears it)
    useEffect(() => {
        onTabLabelChangeRef.current?.(connectionName.trim());
    }, [connectionName]);
    // handleEdit hydrates the current icon. Undefined means the form has no
    // custom icon, including an explicit removal; never restore the stored icon
    // as a fallback when saving an edit (#1100).
    const [customIconForSave, setCustomIconForSave] = useState<string | undefined>(undefined);
    const [faviconForSave, setFaviconForSave] = useState<string | undefined>(undefined);
    const [showIconPicker, setShowIconPicker] = useState(false);

    // MTP device-profile form state (list_mtp_devices → fingerprint → save)
    const [mtpDevices, setMtpDevices] = useState<MtpDeviceInfo[]>([]);
    const [mtpDetecting, setMtpDetecting] = useState(false);
    const [mtpDetectError, setMtpDetectError] = useState<string | null>(null);
    const [mtpSelectedDeviceId, setMtpSelectedDeviceId] = useState<string | null>(null);
    const [mtpFingerprint, setMtpFingerprint] = useState<DeviceFingerprint | undefined>(undefined);

    // AeroCloud state
    const [aeroCloudConfig, setAeroCloudConfig] = useState<AeroCloudConfig | null>(null);
    const [aeroCloudLoading, setAeroCloudLoading] = useState(false);

    // Edit state
    const [editingProfileId, setEditingProfileId] = useState<string | null>(null);
    // The id a new profile takes, chosen before a 4shared sign-in so the token
    // is written where the saved profile reads it (renewed once it is used).
    const newFourSharedProfileId = () => `srv_${Date.now()}_${Math.random().toString(36).slice(2, 11)}`;
    const [pendingFourSharedProfileId, setPendingFourSharedProfileId] = useState(newFourSharedProfileId);
    const fourSharedTokenProfileId = editingProfileId || pendingFourSharedProfileId;
    const editingProfileIdRef = useRef<string | null>(null);
    // True while an edit still loads the stored secrets into the form.
    const [editHydrating, setEditHydrating] = useState(false);
    // Snapshot of the (protocol, providerId) pair captured when the user
    // entered edit mode. Used by `modeChanged` to detect when the operator
    // has switched to a different mode of the SAME provider group (issue
    // #215). When that happens the footer offers "Save as new" + "Convert"
    // instead of the standard in-place Save.
    const [originalEditMode, setOriginalEditMode] = useState<{
        protocol: ProviderType;
        providerId?: string;
    } | null>(null);
    const [savedServersUpdate, setSavedServersUpdate] = useState(0);
    const [showPassword, setShowPassword] = useState(false);
    // Twake Drive sign-in (browser round trip, dynamic client registration).
    const [twakeSigningIn, setTwakeSigningIn] = useState(false);
    const [twakeSignInError, setTwakeSignInError] = useState<string | null>(null);
    const twakeSignInTokenRef = useRef<string | null>(null);
    // Proton Drive native client: browser sign-in through Proton's session
    // fork. The session goes straight to the vault, never into this form.
    const protonNativeAvailable = useProtonNativeAvailable();
    // Whether the native Proton Drive form shows, and whether its profile (or,
    // before the first save, the pending sign-in) has a session.
    const protonNativeForm = protocol === 'proton' && isProtonNative(connectionParams.options);
    const {
        signingIn: protonSigningIn, signedIn: protonSignedIn, error: protonSignInError,
        signIn: protonSignIn, signOut: protonSignOut, cancel: cancelProtonSignIn,
        clearError: clearProtonSignInError,
    } = useProtonSignIn({
        active, nativeForm: protonNativeForm, available: protonNativeAvailable,
        profileId: editingProfileId, params: connectionParams, onParamsChange: onConnectionParamsChange,
    });

    // Reveal toggle for the optional Filen CLI API Key field.
    const [showFilenApiKey, setShowFilenApiKey] = useState(false);

    // Provider selection state (for S3/WebDAV)
    const [showAdvanced, setShowAdvanced] = useState(false);
    const [advancedUnlocked, setAdvancedUnlocked] = useState(false);
    const [showAdvancedWarning, setShowAdvancedWarning] = useState(false);
    const [selectedProviderId, setSelectedProviderId] = useState<string | null>(
        connectionParams.providerId ? connectionParams.providerId : null
    );
    const selectedProvider = selectedProviderId ? getProviderById(selectedProviderId) : null;
    // Group-wide account links: when the active config belongs to a provider
    // mode group (Koofr, OpenDrive, Filen, FileLu), the "Create Account" /
    // "Generate password" buttons resolve from any preset in the group, not
    // just the active mode's own preset. Preset-less native modes (Koofr API,
    // OpenDrive API) otherwise carried no provider and the buttons vanished
    // when switching to them (#215). Every surface in a group hits the same
    // account, so the same signup / password page is correct for all tabs.
    const groupAccountProviders = modeGroupProviderIds(connectionParams.providerId, connectionParams.protocol)
        .map(getProviderById);
    const accountSignupUrl =
        selectedProvider?.signupUrl
        || groupAccountProviders.find((p) => p?.signupUrl)?.signupUrl;
    const accountPasswordGenUrl =
        selectedProvider?.passwordGenUrl
        || groupAccountProviders.find((p) => p?.passwordGenUrl)?.passwordGenUrl;
    const megaMode = getMegaConnectionMode(connectionParams.options);
    const isMegaCmdMode = megaMode === 'megacmd';
    const activeProviderId = connectionParams.providerId || selectedProviderId || undefined;
    const isFilenDesktopBridge = isFilenDesktopBridgeProvider(activeProviderId);
    const isFilenDesktopS3 = activeProviderId === 'filen-desktop-s3';
    const filenRejectedCharacters = isFilenDesktopS3 ? FILEN_S3_REJECTED_CHARACTERS : FILEN_BRIDGE_REJECTED_CHARACTERS;
    const filenUsernameIssue = isFilenDesktopBridge
        ? filenBridgeCredentialError(connectionParams.username, isFilenDesktopS3 ? FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS : undefined)
        : null;
    const filenPasswordIssue = isFilenDesktopBridge
        ? filenBridgeCredentialError(connectionParams.password, filenRejectedCharacters)
        : null;
    const filenBridgeCredentialIssue = filenUsernameIssue || filenPasswordIssue;
    const filenCredentialRules = (issue: string | null, rejected: string) => (
        <p className={`mt-1.5 text-xs ${issue ? 'text-amber-600 dark:text-amber-400' : 'text-gray-500 dark:text-gray-400'}`}>
            {issue ? `${t('connection.filenBridgeCredentialRejected')} ` : ''}
            {t('connection.filenBridgeCredentialRules', { max: FILEN_BRIDGE_MAX_LENGTH, rejected })}
        </p>
    );
    // Resolve the provider currently targeted by the form so we can warn when
    // it is flagged stable:false. The dev-only protocol grid hides these, but
    // the Add Service list view leaks them into production (#308); swift with no
    // explicit providerId means Blomp, mirroring the save/connect fallbacks below.
    const formProvider = selectedProvider
        || (activeProviderId ? getProviderById(activeProviderId) : null)
        || (protocol === 'swift' ? getProviderById('blomp') : null);

    // The preset whose credential shape applies: a native tile reads the
    // preset of the same account, and Swift follows the auth URL (Blomp only
    // while the URL is Blomp's), see credentialShapePresetId.
    const credentialPresetId = credentialShapePresetId(protocol, connectionParams.server, formProvider?.id);
    const credentialProvider = credentialPresetId ? getProviderById(credentialPresetId) : null;
    const usernameField = credentialProvider?.fields?.find(f => f.key === 'username');
    const passwordField = credentialProvider?.fields?.find(f => f.key === 'password');

    // Telnyx asks only the API key: the form has no username field, and the
    // profile's `username` is the label derived from the key, written as the
    // key changes. The latest params are read again when the digest arrives,
    // so an edit made meanwhile is kept and a key changed since is not labelled.
    const telnyxKeyOnly = protocol === 's3' && credentialProvider?.id === 'telnyx';
    const latestParamsRef = useRef(connectionParams);
    useLayoutEffect(() => { latestParamsRef.current = connectionParams; }, [connectionParams]);
    useEffect(() => {
        if (!telnyxKeyOnly) return;
        const { username, password } = connectionParams;
        let live = true;
        void telnyxFormCredentials(username, password).then((credentials) => {
            const latest = latestParamsRef.current;
            if (!live || !credentials || latest.password !== password || latest.username !== username) return;
            if (credentials.username === username && credentials.password === password) return;
            onConnectionParamsChange({ ...latest, ...credentials });
        });
        return () => { live = false; };
        // eslint-disable-next-line react-hooks/exhaustive-deps -- relabel only when the credentials or the preset change
    }, [telnyxKeyOnly, connectionParams.username, connectionParams.password]);
    const usernamePatternIssue = fieldPatternIssue(usernameField, connectionParams.username);
    const passwordPatternIssue = fieldPatternIssue(passwordField, connectionParams.password);
    // A preset's own text names a control of this form by reference, resolved
    // to the label the form shows in the current language.
    const presetText = (text: string) => resolvePresetText(text, formProvider, t);

    // Track which preset fields have been unlocked for editing
    const [presetUnlocked, setPresetUnlocked] = useState<Record<string, boolean>>({});


    // Issue #215: per-mode credential snapshots, in-memory for the lifetime
    // of one edit session. When a saved profile is switched between modes of
    // the same provider group (Filen API <-> Local WebDAV <-> Local S3, etc.)
    // each mode's typed credentials, including options-level secrets like
    // totp_secret / filen_api_key / S3 keys, are stashed under the mode key
    // (providerId || protocol) and restored on return, so switching back no
    // longer wipes the API key and 2FA secret. Cleared when a different
    // profile starts editing to avoid cross-profile leakage.
    const modeCredentialSnapshotsRef = React.useRef<Record<string, {
        username: string;
        password: string;
        server: string;
        port?: number;
        options?: ConnectionParams['options'];
    }>>({});

    // #389: the password value that was hydrated / restored into the form for
    // the CURRENTLY active mode. On edit-save a now-blank field only means
    // "delete the saved password" when a non-empty password was actually shown
    // for this mode and the user cleared it. This distinguishes a deliberate
    // removal from a passwordless mode (Filen API) or an in-flight hydration,
    // so clearing a WebDAV password persists (was silently kept before) without
    // wiping the primary credential of a mode group (would regress #215).
    const editHydratedPasswordRef = React.useRef<string>('');
    // The keyfile path the edit form was hydrated with, so the OAuth edit Save
    // can tell a re-pointed keyfile from the one already stored (#369).
    const editHydratedKeyfilePathRef = React.useRef<string>('');

    // Issue #215: opt-in to PERSIST the per-mode snapshots to the encrypted
    // vault so they survive a restart (one profile per account, switch protocol
    // freely). Mirrors profile.persistModeCredentials; only meaningful for
    // profiles whose provider/protocol belongs to a mode group.
    const [persistModeCredentials, setPersistModeCredentials] = useState(false);
    // P3: AeroCrypt Profile binding (transparent encrypted overlay on the dual-panel).
    // Ehud #276 (17324431): a collapsible "Wrappers / Overlays" parent keeps the Quick
    // Connect page tidy while staying collapsible. Collapsed by default (owner 2026-09-24):
    // the overlay is an advanced option most users never touch, and an open section
    // costs vertical space on every provider form. In edit mode it opens only when an
    // overlay is actually bound (see hydration below).
    const [overlaysExpanded, setOverlaysExpanded] = useState(false);
    const [aeroCryptEnabled, setAeroCryptEnabled] = useState(false);
    // No default crypt kind: the user must actively pick aerocrypt vs rclone-crypt
    // (Ehud #276, 2026-06-13: both opt-in, no tap-Enter default). null until chosen.
    const [aeroCryptKind, setAeroCryptKind] = useState<'aerocrypt' | 'rclone-crypt' | null>(null);
    // C-EDIT-GUARD: true when editing a profile that ALREADY has an overlay binding.
    // The remote already holds blobs whose keys derive directly from kind + salt +
    // password, so changing any of them would orphan that data. In that case the
    // kind switch and the credential fields are shown but DISABLED (enable/disable
    // stays active). Changing the password safely needs a re-encrypt / format
    // rewrap, tracked as a separate feature.
    const [overlayBindingLocked, setOverlayBindingLocked] = useState(false);
    const [aeroCryptPassword, setAeroCryptPassword] = useState('');
    // Confirm field for the set-once overlay password: a typo here permanently
    // locks the encrypted blobs, so a live match check is worth the extra field.
    const [aeroCryptConfirm, setAeroCryptConfirm] = useState('');
    const [showAeroCryptPassword, setShowAeroCryptPassword] = useState(false);
    const [aeroCryptWithHeader, setAeroCryptWithHeader] = useState(false);
    const [aeroCryptDefaultSalt, setAeroCryptDefaultSalt] = useState(false);
    // P3.3b: rclone-crypt interop needs salt (password2) + filename/dir-name
    // encryption mode to auto-unlock on connect, mirroring the RcloneCryptUnlock
    // modal. Native AeroCrypt ignores these (config lives in its marker).
    const [aeroCryptSalt, setAeroCryptSalt] = useState('');
    const [showAeroCryptSalt, setShowAeroCryptSalt] = useState(false);
    // rclone-crypt: how the password and salt are written, as typed ('clear')
    // or as rclone.conf keeps them ('obscured'). Editable even on a locked
    // binding, since it describes the stored value without changing it.
    // undefined = not recorded (a binding saved before forms were): it stays
    // that way, read automatically, until the user says.
    const [aeroCryptPasswordForm, setAeroCryptPasswordForm] = useState<CryptSecretForm | undefined>('clear');
    const [aeroCryptSaltForm, setAeroCryptSaltForm] = useState<CryptSecretForm | undefined>('clear');
    // Ehud #215: the stored Crypt password and rclone salt, read back from the
    // vault only when the user presses the eye on a locked (already bound)
    // overlay. Kept apart from aeroCryptPassword/aeroCryptSalt on purpose: those
    // mean "typed, store this", and a revealed secret must not be re-stored or
    // count as an edit.
    const [revealedCrypt, setRevealedCrypt] = useState<{ pw?: string; salt?: string }>({});
    // AeroCrypt Tier 1 keyfile second factor: the PATH is a pointer, not a
    // secret, so unlike the password it is hydrated into the form on edit and
    // stays editable even when the binding is locked (re-pointing after an
    // import moves where the file lives, not the factor itself; a mismatched
    // keyfile fails closed at unlock, the remote config decides).
    const [aeroCryptKeyfilePath, setAeroCryptKeyfilePath] = useState('');
    const [keyfileJustGenerated, setKeyfileJustGenerated] = useState(false);
    const [keyfileError, setKeyfileError] = useState<string | null>(null);
    const [aeroCryptFilenameEnc, setAeroCryptFilenameEnc] = useState<'standard' | 'obfuscate' | 'off'>('standard');
    const [aeroCryptDirNameEnc, setAeroCryptDirNameEnc] = useState(true);
    // P3 follow-up (#369): optional user-pinned remote anchor for the overlay.
    // Empty means "use the profile Remote Path" (preserves today's behavior and
    // all existing profiles). A non-empty value is interpreted RELATIVE to the
    // Remote Path (#369): a bare subfolder name is nested under it, so the prefix
    // is never re-typed and the anchor can never escape the Remote Path. Resolved
    // via resolveOverlayScope() and persisted into aeroCryptOverlay.remoteScope.
    const [overlaysRemotePath, setOverlaysRemotePath] = useState('');
    const [overlaysRemotePathError, setOverlaysRemotePathError] = useState<string | null>(null);

    // Re-validate overlays remote path whenever the baseline remoteDir changes
    // (user edits Remote Path after typing a scope, or on hydration).
    useEffect(() => {
        // One line on purpose: overlayScope.test.ts counts the lines that
        // resolve or validate a scope (each must pass the protocol), and the
        // scope is resolved once here for both checks below.
        const resolvedScope = resolveOverlayScope(overlaysRemotePath, quickConnectDirs.remoteDir, protocol), valid = isValidOverlayScope(resolvedScope, quickConnectDirs.remoteDir, protocol);
        // A crypt overlay folder still holding `{username}` once the user name
        // is filled would anchor the overlay at a folder named after the
        // placeholder, and uploads to the real one would go up unencrypted: the
        // backend refuses to unlock it, and this error blocks every save path
        // (`overlaySaveBlocked`). The check runs on the scope as saved: a
        // relative Overlays Path is nested under the Remote Path, whose
        // template it then carries.
        if (aeroCryptEnabled && providerSupportsCryptOverlay(protocol) && hasUnresolvedUsernameTemplate(
            expandUsernameInPath(resolvedScope, connectionParams.username),
        )) {
            setOverlaysRemotePathError(USERNAME_TEMPLATE_UNRESOLVED);
            return;
        }
        if (!overlaysRemotePath && !overlaysRemotePathError) return;
        // Validate the RESOLVED scope: a bare subfolder name is nested under the
        // Remote Path (#369 relative UX), so it is always in scope and the error
        // never fires for normal input; the guard only survives as a safety net.
        setOverlaysRemotePathError(valid ? null : t('aerocryptProfile.overlaysRemotePathInvalid'));
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [overlaysRemotePath, quickConnectDirs.remoteDir, protocol, t, aeroCryptEnabled, connectionParams.username]);

    // The overlay section back to the fresh-form default. A profile made after
    // an edit session must not inherit that session's overlay: its locked
    // binding, its secrets, or a form choice ("pasted from rclone.conf") that
    // would then be recorded for values typed as they are.
    const resetOverlayForm = () => {
        setAeroCryptEnabled(false);
        setOverlaysExpanded(false);
        setOverlayBindingLocked(false);
        setAeroCryptKind(null);
        setAeroCryptPassword('');
        setAeroCryptConfirm('');
        setRevealedCrypt({});
        setShowAeroCryptPassword(false);
        setShowAeroCryptSalt(false);
        setShowPassword(false);
        setShowFilenApiKey(false);
        setAeroCryptSalt('');
        setAeroCryptPasswordForm('clear');
        setAeroCryptSaltForm('clear');
        setAeroCryptFilenameEnc('standard');
        setAeroCryptDirNameEnc(true);
        setAeroCryptWithHeader(false);
        setAeroCryptDefaultSalt(false);
        setAeroCryptKeyfilePath('');
        setKeyfileJustGenerated(false);
        setKeyfileError(null);
        setOverlaysRemotePath('');
        setOverlaysRemotePathError(null);
        editHydratedPasswordRef.current = '';
        editHydratedKeyfilePathRef.current = '';
    };

    // The only way an edit session ends (save, save as new, convert, cancel,
    // protocol change), so none of them can skip the overlay reset.
    const endEditSession = () => {
        setEditingProfileId(null);
        editingProfileIdRef.current = null;
        setOriginalEditMode(null);
        resetOverlayForm();
        onEditSessionEnd?.();
    };

    // Issue #215: MEGAcmd WebDAV endpoint auto-fetch state. Running
    // `mega-webdav /` (same idempotent call that warms the bridge for the
    // quota probe) prints the served URL, so the operator no longer has to
    // copy it from the MEGAcmd terminal.
    const [megaWebdavFetching, setMegaWebdavFetching] = useState(false);
    const [megaWebdavError, setMegaWebdavError] = useState<string | null>(null);
    // #215 follow-up: true when the active local-bridge mode's helper app
    // (Filen Desktop / MEGAcmd) is confidently not installed (🔴). Disables the
    // connect/save button. Reported by ProviderModeTabs -> BridgeStatusBanner.
    const [bridgeSaveBlocked, setBridgeSaveBlocked] = useState(false);
    // Active local-bridge 🔴/🟠/🟢 state (idea D): collapses the "Setup … first"
    // box once the bridge is active. undefined for non-bridge providers.
    const [bridgeUiState, setBridgeUiState] = useState<'red' | 'amber' | 'green' | undefined>(undefined);
    // Whether the active mode is a local-bridge mode (Filen Desktop / MEGAcmd),
    // computed synchronously so the collapsible setup box knows at mount and does
    // not flash open before an effect reports it (#215 idea D flash fix).
    const activeBridgeKind = (() => {
        const pid = selectedProviderId || connectionParams.providerId;
        const g = findActiveModeGroup(pid, protocol);
        return g ? findActiveMode(g, pid, protocol, connectionParams.options)?.bridgeKind : undefined;
    })();
    const isBridgeMode = !!activeBridgeKind;

    // The active user's saved profiles, reloaded after every save and on
    // serversRefreshKey: the suggested-name check and the OAuth edit Save
    // compare against it. A failed read keeps the last list it had; the OAuth
    // edit Save does not depend on it (see oauthEditHasChanges).
    const [savedProfiles, setSavedProfiles] = useState<ServerProfile[]>([]);

    useEffect(() => {
        let cancelled = false;
        (async () => {
            try {
                const loaded = await loadSavedServerProfiles();
                if (!cancelled) setSavedProfiles(loaded);
            } catch (e) {
                logger.warn('Saved profiles could not be loaded for the connection form', e);
            }
        })();
        return () => { cancelled = true; };
    }, [savedServersUpdate, serversRefreshKey]);
    const [securityInfoOpen, setSecurityInfoOpen] = useState(false);
    const [gitHubAlert, setGitHubAlert] = useState<{ title: string; message: string; type: 'warning' | 'error' | 'info' } | null>(null);
    // Requested 79: the confirmation of a Proton Drive switch between the API
    // and the CLI, answered by the dialog below.
    const [protonSwitchPrompt, setProtonSwitchPrompt] = useState<{
        name: string;
        plan: ProtonSwitchPlan;
        resolve: (confirmed: boolean) => void;
    } | null>(null);
    const [gitHubDeviceFlow, setGitHubDeviceFlow] = useState<{ userCode: string; verificationUri: string; deviceCode: string; interval: number } | null>(null);
    const [gitHubDeviceFlowLoading, setGitHubDeviceFlowLoading] = useState(false);
    const [gitHubPemLoading, setGitHubPemLoading] = useState(false);
    const [gitHubPemInVault, setGitHubPemInVault] = useState(false);
    const [gitHubAppFieldsLocked, setGitHubAppFieldsLocked] = useState(false);
    const [gitHubAppIdsLoading, setGitHubAppIdsLoading] = useState(false);

    // Auto-populate App ID + Installation ID from vault when switching to App (.pem) mode
    useEffect(() => {
        const currentMode = connectionParams.options?.githubAuthMode;
        if (currentMode !== 'app') {
            setGitHubPemInVault(false);
            return;
        }
        // Race guard: capture mode at effect start, check before applying async results
        let cancelled = false;
        const appId = connectionParams.options?.githubAppId?.trim();
        const installId = connectionParams.options?.githubInstallationId?.trim();

        if (appId && installId) {
            invoke('github_has_vault_pem', { appId, installationId: installId })
                .then((has) => {
                    if (cancelled) return;
                    setGitHubPemInVault(has as boolean);
                    setGitHubAppFieldsLocked(has as boolean);
                })
                .catch(() => { if (!cancelled) { setGitHubPemInVault(false); setGitHubAppFieldsLocked(false); } });
        } else {
            setGitHubAppIdsLoading(true);
            invoke('github_get_app_credentials')
                .then((result) => {
                    if (cancelled) return;
                    const creds = result as { app_id?: string; installation_id?: string } | null;
                    if (creds?.app_id && creds?.installation_id) {
                        onConnectionParamsChange({
                            ...connectionParams,
                            options: {
                                ...connectionParams.options,
                                githubAppId: creds.app_id,
                                githubInstallationId: creds.installation_id,
                            },
                        });
                        invoke('github_has_vault_pem', { appId: creds.app_id, installationId: creds.installation_id })
                            .then((has) => {
                                if (cancelled) return;
                                setGitHubPemInVault(has as boolean);
                                setGitHubAppFieldsLocked(has as boolean);
                            })
                            .catch(() => { if (!cancelled) { setGitHubPemInVault(false); setGitHubAppFieldsLocked(false); } });
                    } else {
                        setGitHubPemInVault(false);
                        setGitHubAppFieldsLocked(false);
                    }
                })
                .catch(() => { if (!cancelled) { setGitHubPemInVault(false); setGitHubAppFieldsLocked(false); } })
                .finally(() => setGitHubAppIdsLoading(false));
        }
        return () => { cancelled = true; };
    }, [connectionParams.options?.githubAuthMode]);

    // SEC-GH-001: Check if PAT/OAuth token exists in vault (token stays backend-side)
    const [hasVaultToken, setHasVaultToken] = useState(false);
    useEffect(() => {
        const mode = connectionParams.options?.githubAuthMode;
        if (mode !== 'pat' && mode !== 'authorize' && mode !== undefined) return;
        invoke('github_get_pat')
            .then(() => setHasVaultToken(true))
            .catch(() => setHasVaultToken(false));
    }, [connectionParams.options?.githubAuthMode]);

    // Fetch AeroCloud config when AeroCloud is selected
    useEffect(() => {
        if (protocol === 'aerocloud') {
            setAeroCloudLoading(true);
            invoke<AeroCloudConfig>('get_cloud_config')
                .then(config => {
                    setAeroCloudConfig(config);
                    setAeroCloudLoading(false);
                })
                .catch(() => {
                    setAeroCloudConfig(null);
                    setAeroCloudLoading(false);
                });
        }
    }, [protocol]);

    // IntroHub: what closing this tab would lose. Everything a save writes.
    useEffect(() => {
        draft?.update({
            protocol,
            providerId: connectionParams.providerId,
            server: connectionParams.server,
            port: connectionParams.port,
            username: connectionParams.username,
            quickConnectDirs,
            connectionName,
            customIconForSave,
            persistModeCredentials,
            loaded: { password: connectionParams.password, options: connectionParams.options, aeroCryptKeyfilePath, mtpFingerprint },
            overlay: {
                aeroCryptEnabled, aeroCryptKind, aeroCryptPassword, aeroCryptSalt, aeroCryptPasswordForm, aeroCryptSaltForm,
                aeroCryptWithHeader, aeroCryptDefaultSalt, aeroCryptFilenameEnc, aeroCryptDirNameEnc, overlaysRemotePath,
            },
        }, { settled: !editHydrating && !mtpDetecting && !gitHubAppIdsLoading, editing: !!editingProfileId });
    });

    // The AeroShare body keeps its own fields and tells whether they changed.
    const reportOwnFields = useCallback((guard: GuardKind | null) => draft?.setOwnFields(guard), [draft]);
    // So does a sign-in panel: only the sign-in stores its fields, not Save.
    const [signInEdited, setSignInEdited] = useState(false);
    const reportSignInFields = useCallback((edited: boolean) => {
        setSignInEdited(edited);
        reportOwnFields(edited ? 'dirty' : null);
    }, [reportOwnFields]);

    // IntroHub: auto-enter edit mode when editingProfile prop is provided
    useEffect(() => {
        if (editingProfile && editingProfile.id !== editingProfileId) {
            setEditHydrating(true);
            void handleEdit(editingProfile).finally(() => setEditHydrating(false));
        }
    // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [editingProfile?.id]);

    // IntroHub: auto-select provider when providerId comes from Discover tab
    useEffect(() => {
        if (connectionParams.providerId && !editingProfile && !selectedProviderId) {
            const provider = getProviderById(connectionParams.providerId);
            if (provider) {
                handleProviderSelect(provider);
            }
        }
    // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [connectionParams.providerId]);

    // Hydrate MTP fingerprint when editing a saved device profile (or clear when leaving mtp).
    // On edit: auto-detect attached devices and preselect the fingerprint match so
    // the user does not need a manual Detect click (live-test LT5).
    useEffect(() => {
        if (!isMtp) {
            setMtpDevices([]);
            setMtpDetectError(null);
            setMtpSelectedDeviceId(null);
            setMtpFingerprint(undefined);
            return;
        }
        if (!editingProfile?.deviceFingerprint) {
            return;
        }
        setMtpFingerprint(editingProfile.deviceFingerprint);
        setMtpSelectedDeviceId(null);
        let cancelled = false;
        setMtpDetecting(true);
        setMtpDetectError(null);
        void (async () => {
            try {
                const devices = await listMtpDevices();
                if (cancelled) return;
                setMtpDevices(devices || []);
                if (!devices || devices.length === 0) {
                    setMtpDetectError(t('connection.mtpNoDevices'));
                    return;
                }
                const live = matchLiveDevice(
                    editingProfile.deviceFingerprint?.canonical,
                    devices,
                );
                if (live) {
                    setMtpSelectedDeviceId(live.deviceId);
                    // Refresh fingerprint from live row; keep saved profile name.
                    const fp = deviceFingerprintFromMtpInfo(live);
                    if (fp) setMtpFingerprint(fp);
                }
            } catch (e) {
                if (cancelled) return;
                const msg = e instanceof Error ? e.message : String(e);
                setMtpDevices([]);
                setMtpDetectError(msg || t('connection.mtpDetectFailed'));
            } finally {
                if (!cancelled) setMtpDetecting(false);
            }
        })();
        return () => {
            cancelled = true;
        };
    }, [isMtp, editingProfile?.id, editingProfile?.deviceFingerprint, t]);

    const detectMtpDevices = async () => {
        setMtpDetecting(true);
        setMtpDetectError(null);
        try {
            const devices = await listMtpDevices();
            setMtpDevices(devices || []);
            if (!devices || devices.length === 0) {
                setMtpDetectError(t('connection.mtpNoDevices'));
            } else if (editingProfile?.deviceFingerprint?.canonical) {
                // Manual Detect while editing: re-preselect the saved device.
                const live = matchLiveDevice(
                    editingProfile.deviceFingerprint.canonical,
                    devices,
                );
                if (live) {
                    setMtpSelectedDeviceId(live.deviceId);
                    const fp = deviceFingerprintFromMtpInfo(live);
                    if (fp) setMtpFingerprint(fp);
                }
            }
        } catch (e) {
            const msg = e instanceof Error ? e.message : String(e);
            setMtpDevices([]);
            setMtpDetectError(msg || t('connection.mtpDetectFailed'));
        } finally {
            setMtpDetecting(false);
        }
    };

    const selectMtpDevice = (deviceId: string) => {
        setMtpSelectedDeviceId(deviceId);
        const device = mtpDevices.find((d) => d.deviceId === deviceId);
        if (!device) {
            setMtpFingerprint(undefined);
            return;
        }
        const fp = deviceFingerprintFromMtpInfo(device);
        setMtpFingerprint(fp);
        // Suggest profile name from device display name when the field is empty
        // or still the previous device name.
        const suggestion = device.displayName?.trim() || fp?.model || 'MTP device';
        if (!connectionName.trim() || connectionName === connectionParams.server) {
            setConnectionName(suggestion);
        }
        onConnectionParamsChange({
            ...connectionParams,
            server: suggestion,
            port: 0,
            username: '',
            password: '',
            protocol: 'mtp',
            providerId: connectionParams.providerId || 'mtp-portable',
        });
    };

    // Store a credential in the universal vault
    const writeProfileCredential: ProfileCredentialWriter = async (account, password) => {
        if (password === null) await invoke('delete_credential', { account });
        else await invoke('store_credential', { account, password });
    };

    const tryStoreCredential = async (account: string, password: string | undefined, write: ProfileCredentialWriter = writeProfileCredential): Promise<boolean> => {
        if (!password) return false;
        try {
            await write(account, password);
            return true;
        } catch (err) {
            console.error('Failed to store credential:', err);
            return false;
        }
    };

    // Issue #230: the Filen CLI API key is a long-lived secret, so it must live
    // in the secure vault (exactly like passwords), never inside the saved
    // profile's options (which get serialised to localStorage / the profile
    // store). Strip it from `options`, persist it under filen_api_key_<id>, and
    // return whether a key is now stored so the caller can set the profile flag.
    // `hadStored` preserves an existing vault key when the form field is left
    // blank on edit, mirroring how a blank password keeps the stored credential.
    const stashFilenApiKey = async (
        profileId: string,
        options: ProviderOptions,
        hadStored?: boolean,
        write: ProfileCredentialWriter = writeProfileCredential,
    ): Promise<boolean> => {
        if (!('filen_api_key' in options)) return !!hadStored;
        const key = options.filen_api_key;
        delete options.filen_api_key;
        if (key && key.trim()) {
            return tryStoreCredential(`filen_api_key_${profileId}`, key, write);
        }
        // The field was present but cleared. On edit the key is hydrated into the
        // form (the saved profile options never carry it), so a blank value here
        // is an explicit "remove the key", not the password-style "left blank to
        // keep". Delete the vaulted key (idempotent) and report none stored, so
        // the green Save persists the removal exactly like "Convert to <mode>"
        // does. Previously this returned `hadStored`, silently keeping the vault
        // key so reopening re-hydrated the "deleted" key (issues #128 / #215).
        if (hadStored) {
            try {
                await write(`filen_api_key_${profileId}`, null);
            } catch (err) {
                console.error('Failed to delete Filen API key credential:', err);
            }
        }
        return false;
    };

    // Issue #215: Detect when the operator has switched to a different
    // mode of the SAME provider group while editing a saved profile (e.g.
    // Koofr WebDAV -> Koofr Native API, FileLu API -> FileLu S3). When
    // true, the footer offers "Save as new" + "Convert to <mode>" instead
    // of the standard in-place Save, to avoid silently mutating a saved
    // profile across structurally different credential shapes.
    const modeChanged = useMemo(() => {
        if (!editingProfileId || !originalEditMode || !protocol) return false;
        const currentProviderId = selectedProviderId || connectionParams.providerId || undefined;
        const origProviderId = originalEditMode.providerId || undefined;
        if (protocol === originalEditMode.protocol && currentProviderId === origProviderId) {
            return false;
        }
        const oldGroup = findActiveModeGroup(origProviderId, originalEditMode.protocol);
        const newGroup = findActiveModeGroup(currentProviderId, protocol);
        return !!oldGroup && oldGroup === newGroup;
    }, [editingProfileId, originalEditMode, protocol, selectedProviderId, connectionParams.providerId]);

    // Issue #215: the persist-credentials opt-in is only meaningful when the
    // active provider/protocol is part of a mode group (one account, several
    // protocols). Outside a group there is a single credential set, already
    // handled by the standard per-profile vault entry.
    const inModeGroup = useMemo(
        () => !!protocol && !!findActiveModeGroup(activeProviderId, protocol),
        [activeProviderId, protocol],
    );

    // Issue #215 (Ehud): hide the opt-in for groups whose modes share one
    // credential set (Koofr, OpenDrive). There is nothing to remember per
    // protocol because both surfaces use the same email + password, already
    // saved with the profile. With the checkbox hidden, `persistModeCredentials`
    // stays at its default (false) for new profiles, so no per-mode snapshots
    // are written; the save logic continues to key off `inModeGroup`.
    const showPersistCheckbox = useMemo(() => {
        if (!protocol) return false;
        const group = findActiveModeGroup(activeProviderId, protocol);
        return !!group && !group.sharedCredentials;
    }, [activeProviderId, protocol]);

    // Mode-stash key: uniquely identifies a mode within a group. It MUST include
    // the protocol, not just the providerId. Koofr's native API is preset-less
    // (its providerId falls back to the protocol 'koofr') while its WebDAV
    // preset's providerId is ALSO 'koofr', so a providerId-only key collided:
    // switching API->WebDAV in edit stashed the API creds under 'koofr' and then
    // restored them as the WebDAV mode, leaking the bare app.koofr.net endpoint
    // over the preset's https://app.koofr.net/dav/Koofr -> 404 on every switch
    // (#385). Normalizing a legacy native whose providerId === protocol back to
    // preset-less keeps the native key stable however the profile persisted it.
    const modeStashKey = (providerId: string | null | undefined, proto: string): string => {
        const pid = providerId && providerId !== proto ? providerId : '';
        return `${pid}|${proto}`;
    };

    // Legacy persisted snapshots (pre collision-free keys) used
    // `providerId || protocol` as the map key. Re-key them to the current
    // `pid|proto` form at hydrate time, so per-mode credentials saved before
    // the rekey keep restoring instead of coming up blank, and the old-format
    // entries do not linger in the vault map as dead secrets. For the one
    // historic collision (Koofr: both modes hashed to 'koofr') the surviving
    // entry deterministically lands on the group's first matching mode.
    const migrateLegacyModeKeys = (
        persisted: ModeCredentialMap,
        group: ReturnType<typeof findActiveModeGroup>
    ): ModeCredentialMap => {
        if (!group) return persisted;
        const out: ModeCredentialMap = { ...persisted };
        for (const mode of group.modes) {
            const proto = mode.protocol as string;
            const legacyKey = mode.providerId || proto;
            const newKey = modeStashKey(mode.providerId, proto);
            if (legacyKey !== newKey && out[legacyKey] && !out[newKey]) {
                out[newKey] = out[legacyKey];
                delete out[legacyKey];
            }
        }
        return out;
    };

    // The stash key of the currently-active mode, matching the oldKey/newKey
    // convention in handleProtocolChange.
    const computeActiveModeKey = (): string => {
        const pid = selectedProviderId || connectionParams.providerId || undefined;
        return modeStashKey(pid, protocol as string);
    };

    // The full per-mode map to persist: every stashed mode plus the live one.
    const buildModeCredentialMap = (): ModeCredentialMap => {
        const map: ModeCredentialMap = { ...modeCredentialSnapshotsRef.current };
        map[computeActiveModeKey()] = {
            username: connectionParams.username,
            password: connectionParams.password,
            server: connectionParams.server,
            port: connectionParams.port,
            options: connectionParams.options ? { ...connectionParams.options } : undefined,
        };
        return map;
    };

    // The connection or the profile stands, but its secret will be asked for again.
    const reportSecretNotSaved = (err: unknown) => {
        logger.warn('A secret could not be saved', err);
        window.dispatchEvent(new CustomEvent('aeroftp-toast', {
            detail: { type: 'error', title: t('toast.saveFailed'), message: String(err), important: true },
        }));
    };

    // Write or clear the persisted per-mode snapshots for a profile depending on
    // the opt-in. Called from saveToServers for both the edit and new branches.
    const syncPersistedModeCredentials = async (profileId: string): Promise<boolean> => {
        if (persistModeCredentials && inModeGroup) {
            try {
                await storeModeCredentials(profileId, buildModeCredentialMap());
            } catch (err) {
                reportSecretNotSaved(err);
                return false;
            }
        } else {
            await deleteModeCredentials(profileId);
        }
        return true;
    };

    // P3: the AeroCrypt overlay binding is offered only on backends where a
    // transparent crypt overlay actually applies (shared predicate with the
    // runtime context-menu entries in App.tsx). Media-only and repo APIs are
    // excluded: an encrypted overlay there is confusing and corrupts uploads.
    const overlayEligible = providerSupportsCryptOverlay(protocol);
    // What `aeroCryptOverlayFields` saves: without a kind there is no overlay yet.
    const overlayChosen = aeroCryptEnabled && overlayEligible && !!aeroCryptKind;
    // The Swift form says that the files travel in clear before a connect does.
    const swiftSecurity = protocol === 'swift'
        ? connectionSecurity({ ...connectionParams, protocol, providerId: selectedProviderId ?? connectionParams.providerId }, overlayChosen)
        : undefined;
    // C-EDIT-GUARD: kind + credential fields are read-only when editing a profile
    // that already carries an overlay binding (its remote holds keyed blobs).
    const overlayFieldsLocked = overlayBindingLocked && !!editingProfileId;
    // #369: the Remote Path is NOT one of those fields. It is only the folder the
    // session lands in; nothing in the crypt derivation depends on it (the master
    // key comes from password + salt, filename keys from HKDF over the master key,
    // and names are encrypted per segment), and the anchor lives in its own
    // remoteScope field. Locking it forced a full teardown of the overlay just to
    // land somewhere else. It stays editable, with one rule: it must remain the
    // Overlays Path or one of its parents, otherwise the encrypted folder would
    // sit outside the session and the vault would look empty.
    const pinnedOverlayAnchor = overlayFieldsLocked ? normalizeOverlayAnchor(overlaysRemotePath) : '';
    const remotePathEscapesOverlay =
        !!pinnedOverlayAnchor
        && !isValidOverlayScope(pinnedOverlayAnchor, quickConnectDirs.remoteDir, protocol);
    // Node 2: enabling an overlay on an EXISTING profile that had none means its
    // remote may already hold plaintext files; those stay unencrypted and render
    // as an undecryptable mix under the overlay. Warn (do not block: a brand-new
    // empty remote is a legitimate case).
    const overlayNewlyBound = !!editingProfileId && aeroCryptEnabled && !overlayBindingLocked;
    // #322: when binding a new crypt overlay, the set-once password's confirm
    // must match before the profile can be saved (a typo locks the blobs forever).
    const aeroCryptConfirmMismatch = aeroCryptEnabled && overlayEligible && !overlayFieldsLocked && !!aeroCryptPassword && aeroCryptConfirm !== aeroCryptPassword;

    // D1-D3 entropy gate (reuse PasswordStrengthBar visual signal + length floor).
    // One floor, level 4 and 20 characters: see `requiredLen` below for why the
    // two tiers and the attestation checkbox this comment used to describe are
    // gone from the GUI. The CLI still has both, on purpose.
    const pwLen = aeroCryptPassword.length;
    const strengthLevel = useMemo(() => {
        // Lightweight mirror of the bar's internal compute for gating (level 0-4).
        if (!aeroCryptPassword) return 0;
        let sc = Math.min(pwLen * 4, 40);
        const variety = [/[a-z]/.test(aeroCryptPassword), /[A-Z]/.test(aeroCryptPassword), /[0-9]/.test(aeroCryptPassword), /[^a-zA-Z0-9]/.test(aeroCryptPassword)].filter(Boolean).length;
        sc += variety * 10;
        if (variety >= 3 && pwLen >= 12) sc += 10;
        if (variety >= 4 && pwLen >= 16) sc += 10;
        sc = Math.max(0, Math.min(100, sc));
        return sc < 20 ? 0 : sc < 40 ? 1 : sc < 60 ? 2 : sc < 80 ? 3 : 4;
    }, [aeroCryptPassword, pwLen]);

    // Password floor for default-salt mode, matching the backend's own gate
    // (`enforce_default_salt_entropy`, tier "128"). Ehud #369: the 128/256 radios
    // that used to pick between two floors never reached the backend at all, so
    // the stricter one was UI-only theatre; the password strength meter already
    // tells the user where they stand.
    const requiredLen = 20;
    const meetsEntropy = strengthLevel === 4 && pwLen >= requiredLen;
    const canToggleDefaultSalt = meetsEntropy;
    // The toggle IS the intent, with no second silent gate: an attestation
    // checkbox used to sit between the two, and leaving it unticked quietly
    // created a per-vault-salt vault while the toggle still read as on (#276).
    // Weakening the password after ticking the toggle now blocks the save
    // instead of silently downgrading the mode.
    const effectiveUseDefaultSalt = aeroCryptDefaultSalt;
    const defaultSaltEntropyMismatch =
        aeroCryptEnabled && overlayEligible && !overlayFieldsLocked
        && aeroCryptKind === 'aerocrypt' && aeroCryptDefaultSalt && !meetsEntropy;
    // rclone-crypt: a form recorded for one secret and not the other, as after
    // answering a refusal for the password only. Saved that way, the other
    // stays on the reading the refusal was about: both, before Save.
    const cryptFormsHalfRecorded =
        aeroCryptEnabled && overlayEligible && aeroCryptKind === 'rclone-crypt'
        && secretFormsHalfRecorded({ password: aeroCryptPasswordForm, salt: aeroCryptSaltForm });
    // The one overlay gate every save path applies before it builds the
    // overlay fields (saveToServers, Save as new, the mode conversion, the
    // OAuth edit Save and both OAuth sign-in completions), and that disables
    // their buttons: a confirm that disagrees with a set-once password (#322),
    // an invalid or unresolved Overlays Remote Path (#369, `{username}`),
    // default-salt intent the backend would reject for entropy (#276), and an
    // rclone-crypt form recorded for one secret only.
    const overlaySaveBlocked = aeroCryptConfirmMismatch || !!overlaysRemotePathError || defaultSaltEntropyMismatch || cryptFormsHalfRecorded;

    // A sign-in component (OAuthConnect, FourSharedConnect) has already swapped
    // the backend when its onConnected runs (`swapBackend`, which put the live
    // tab aside first). The swap it reports on is the one that settled last
    // (`latestSettledBackendSwapToken`, read here, in the task of that settle).
    // The hand-off asks App first: a sign-in whose swap was overtaken by a
    // later one, or by a connect, no longer owns the backend and is refused.
    // Every exit that does not hand the connection to App (an overlay gate, a
    // failed profile read or save, a throw, a refused hand-off) reports it, and
    // App puts aside a tab opened while the swap ran. App's connect parks
    // first, synchronously, so once the hand-off is called the tab is parked.
    const afterBackendSwap = <A extends unknown[]>(handler: (handOff: (params?: ConnectionParams) => void, ...args: A) => Promise<void>) =>
        async (...args: A) => {
            const token = latestSettledBackendSwapToken();
            let handedOff = false;
            const handOff = (params?: ConnectionParams) => {
                const request = { token, accepted: true };
                window.dispatchEvent(new CustomEvent('aeroftp-sign-in-handoff', { detail: request }));
                if (!request.accepted) return;
                handedOff = true;
                onConnect(params);
            };
            try {
                await handler(handOff, ...args);
            } finally {
                if (!handedOff) window.dispatchEvent(new CustomEvent('aeroftp-sign-in-abandoned', { detail: { token } }));
            }
        };

    // P3: build the overlay-binding profile fields + stash the overlay password
    // in the vault under aerocrypt_overlay_pw_<id> (mirrors stashFilenApiKey).
    // Always returns explicit values so disabling the toggle on an existing
    // profile clears the binding. The password is never written to the JSON.
    const aeroCryptOverlayFields = async (profileId: string, hadStored?: boolean, hadStoredSalt?: boolean, hadStoredKeyfile?: boolean, write: ProfileCredentialWriter = writeProfileCredential): Promise<Partial<ServerProfile>> => {
        // No kind chosen yet means the overlay was enabled but not actively
        // configured: build no binding (fail to plaintext, never a default cipher).
        if (!aeroCryptEnabled || !overlayEligible || !aeroCryptKind) {
            return { aeroCryptOverlay: undefined, hasStoredAeroCryptPassword: false, hasStoredAeroCryptSalt: false, hasStoredAeroCryptKeyfilePath: false };
        }
        const isRclone = aeroCryptKind === 'rclone-crypt';
        let pwStored = !!hadStored;
        if (aeroCryptPassword && aeroCryptPassword.trim()) {
            pwStored = await tryStoreCredential(`aerocrypt_overlay_pw_${profileId}`, aeroCryptPassword, write);
        }
        // rclone-crypt salt (password2): stored in the vault like the password, never
        // in the JSON. Native AeroCrypt has no salt field (config carries the salt).
        let saltStored = isRclone ? !!hadStoredSalt : false;
        if (isRclone && aeroCryptSalt && aeroCryptSalt.trim()) {
            saltStored = await tryStoreCredential(`aerocrypt_overlay_salt_${profileId}`, aeroCryptSalt, write);
        }
        // AeroCrypt Tier 1 keyfile: only the PATH is stored (pointer, not secret),
        // under aerocrypt_overlay_keyfile_path_<id>. A blank field keeps the
        // stored path (same convention as the password field).
        let keyfileStored = !isRclone ? !!hadStoredKeyfile : false;
        if (!isRclone && aeroCryptKeyfilePath.trim()) {
            keyfileStored = await tryStoreCredential(`aerocrypt_overlay_keyfile_path_${profileId}`, aeroCryptKeyfilePath.trim(), write);
        }
        return {
            aeroCryptOverlay: {
                enabled: true,
                kind: aeroCryptKind,
                withHeader: aeroCryptWithHeader,
                useDefaultSalt: effectiveUseDefaultSalt,
                // Normalize the pinned anchor (strip trailing/duplicate slashes)
                // so it persists identically to how the backend reads it. A blank
                // or "/" scope collapses to '' and falls back to the Remote Path,
                // preserving today's behavior and every existing profile (#369).
                remoteScope: resolveOverlayScope(overlaysRemotePath, quickConnectDirs.remoteDir, protocol),
                localScope: quickConnectDirs.localDir || '',
                filenameEncryption: isRclone ? aeroCryptFilenameEnc : 'standard',
                ...(isRclone ? { directoryNameEncryption: aeroCryptDirNameEnc } : {}),
                // Written only when known: an unrecorded form stays unrecorded.
                ...(isRclone && aeroCryptPasswordForm ? { passwordForm: aeroCryptPasswordForm } : {}),
                ...(isRclone && aeroCryptSaltForm ? { saltForm: aeroCryptSaltForm } : {}),
                aead: 'auto',
            },
            hasStoredAeroCryptPassword: pwStored,
            hasStoredAeroCryptSalt: saltStored,
            hasStoredAeroCryptKeyfilePath: keyfileStored,
        };
    };

    // Ehud #215: read a stored Crypt secret back from the vault for display, the
    // way the Filen API key is shown on edit. Only on demand (the eye), and
    // race-guarded like the other vault reads: the user may switch profiles
    // while the read is in flight. A secret that cannot be read shows empty.
    const revealStoredCryptSecret = async (which: 'pw' | 'salt') => {
        const id = editingProfileId;
        if (!id || !overlayFieldsLocked || revealedCrypt[which] !== undefined) return;
        const account = which === 'pw' ? `aerocrypt_overlay_pw_${id}` : `aerocrypt_overlay_salt_${id}`;
        const stored = await invoke<string>('get_credential', { account }).catch(() => '');
        // A value recorded as obscured is shown as the secret it stands for.
        const form = which === 'pw' ? aeroCryptPasswordForm : aeroCryptSaltForm;
        const value = stored && aeroCryptKind === 'rclone-crypt' && form === 'obscured'
            ? await invoke<string>('rclone_crypt_secret_for_display', {
                value: stored,
                form,
                field: which === 'pw' ? 'password' : 'salt',
            }).catch(() => stored)
            : stored;
        if (editingProfileIdRef.current === id) {
            setRevealedCrypt((prev) => ({ ...prev, [which]: value || '' }));
        }
    };

    // #385 follow-up: Convert and Save-as-new mint a NEW profile id, but the
    // crypt-overlay password (and rclone salt) live in the vault under the OLD
    // id and the edit form shows them blank ("leave blank to keep"). Without
    // carrying them over, the converted/duplicated profile has no stored crypt
    // secret, so maybeAutoUnlockProfileOverlay bails and the transparent overlay
    // never auto-unlocks on the next connect. Copy the secrets old id -> new id
    // and report what was carried so aeroCryptOverlayFields marks hasStored*
    // correctly. Best-effort: a re-typed password in the form still wins (it
    // overwrites the migrated one under the new id in aeroCryptOverlayFields).
    const migrateCryptCredentials = async (
        oldId: string | null | undefined,
        newId: string,
        write: ProfileCredentialWriter = writeProfileCredential,
    ): Promise<{ hadStored: boolean; hadStoredSalt: boolean; hadStoredKeyfile: boolean }> => {
        let hadStored = false;
        let hadStoredSalt = false;
        let hadStoredKeyfile = false;
        if (!oldId || oldId === newId) return { hadStored, hadStoredSalt, hadStoredKeyfile };
        try {
            const pw = await invoke<string>('get_credential', { account: `aerocrypt_overlay_pw_${oldId}` }).catch(() => '');
            if (pw) hadStored = await tryStoreCredential(`aerocrypt_overlay_pw_${newId}`, pw, write);
            const salt = await invoke<string>('get_credential', { account: `aerocrypt_overlay_salt_${oldId}` }).catch(() => '');
            if (salt) hadStoredSalt = await tryStoreCredential(`aerocrypt_overlay_salt_${newId}`, salt, write);
            const kf = await invoke<string>('get_credential', { account: `aerocrypt_overlay_keyfile_path_${oldId}` }).catch(() => '');
            if (kf) hadStoredKeyfile = await tryStoreCredential(`aerocrypt_overlay_keyfile_path_${newId}`, kf, write);
        } catch { /* best-effort; a missing secret just leaves the field to re-enter */ }
        return { hadStored, hadStoredSalt, hadStoredKeyfile };
    };

    // Tier 1 keyfile pickers. Choose re-points to an existing file; Generate
    // creates a fresh transfer-safe keyfile via the crypt_generate_keyfile
    // command (refuses overwrite, 0600 on unix) and shows the back-it-up
    // warning: losing the keyfile makes its vaults unopenable.
    const handleChooseKeyfile = async () => {
        try {
            const picked = await pickFile({ multiple: false });
            if (typeof picked === 'string' && picked) {
                draft?.choose({ aeroCryptKeyfilePath: picked });
                setAeroCryptKeyfilePath(picked);
                setKeyfileJustGenerated(false);
                setKeyfileError(null);
            }
        } catch {
            // Dialog cancelled or unavailable: keep the current selection.
        }
    };
    const handleGenerateKeyfile = async () => {
        try {
            const target = await pickSave({ defaultPath: 'aeroftp.keyfile' });
            if (!target) return;
            await invoke('crypt_generate_keyfile', { path: target });
            draft?.choose({ aeroCryptKeyfilePath: target });
            setAeroCryptKeyfilePath(target);
            setKeyfileJustGenerated(true);
            setKeyfileError(null);
        } catch (err) {
            setKeyfileError(String(err));
        }
    };

    // Resolved label of the active target mode (for the "Convert to X"
    // button). Falls back to the protocol string when the active mode
    // cannot be resolved.
    const targetModeLabel = useMemo(() => {
        if (!modeChanged || !protocol) return '';
        const currentProviderId = selectedProviderId || connectionParams.providerId || undefined;
        const group = findActiveModeGroup(currentProviderId, protocol);
        if (!group) return protocol;
        const mode = findActiveMode(group, currentProviderId, protocol, connectionParams.options);
        return mode ? modeLabel(mode, t) : protocol;
    }, [modeChanged, protocol, selectedProviderId, connectionParams.providerId, connectionParams.options, t]);

    const normalizeEndpointForDuplicate = (value?: string) => {
        const raw = (value || '').trim();
        if (!raw) return '';
        try {
            const parsed = new URL(raw.includes('://') ? raw : `https://${raw}`);
            const pathname = parsed.pathname.replace(/\/+$/, '').toLowerCase();
            return `${parsed.protocol.toLowerCase()}//${parsed.host.toLowerCase()}${pathname}`;
        } catch {
            return raw.replace(/\/+$/, '').toLowerCase();
        }
    };

    const findDuplicateProfile = (
        profiles: ServerProfile[],
        candidateName: string,
        candidateHost: string,
        candidateUsername?: string,
        excludeId?: string | null,
    ) => {
        const nameKey = candidateName.trim().toLowerCase();
        const hostKey = normalizeEndpointForDuplicate(candidateHost);
        const userKey = (candidateUsername || '').trim().toLowerCase();
        return profiles.find((profile) => {
            if (excludeId && profile.id === excludeId) return false;
            const profileName = (profile.name || '').trim().toLowerCase();
            const profileHost = normalizeEndpointForDuplicate(profile.host);
            const profileUser = (profile.username || '').trim().toLowerCase();
            return profileName === nameKey || (profileHost === hostKey && profileUser === userKey);
        });
    };

    // Save the current connection to saved servers (or update existing)
    // A failed read is not an empty partition; keep all save forms open and
    // stop before credential or profile mutations when the vault is unavailable.
    const readProfilesForSave = async (): Promise<SavedProfilesRead | null> => {
        try {
            return await readSavedServerProfilesForWrite();
        } catch (err) {
            logger.warn('Saved profiles could not be read for Save', err);
            setGitHubAlert({ title: t('toast.saveFailed'), message: String(err), type: 'error' });
            return null;
        }
    };

    const persistProfilesForSave = async (profiles: ServerProfile[], credentials?: ProfileCredentialJournal, userId?: number, revision?: string): Promise<ServerProfile[] | null> => {
        // `userId` binds the write to the account the list was read from (see
        // readSavedServerProfilesForWrite): a switch in between refuses it.
        // The list returned is the one stored, names included: a name another
        // profile holds is stored with " (1)", " (2)", ... (null: not saved).
        try {
            credentials?.assertReady();
            const stored = await storeSavedServerProfiles(profiles, false, userId, revision);
            credentials?.commit();
            return stored;
        } catch (err) {
            try {
                await credentials?.rollback();
            } catch (restoreError) {
                logger.warn('Saved profile credential restoration failed', restoreError);
                setGitHubAlert({ title: t('toast.saveFailed'), message: `${String(err)}; ${String(restoreError)}`, type: 'error' });
                return null;
            }
            logger.warn('Saved profiles could not be written for Save', err);
            setGitHubAlert({ title: t('toast.saveFailed'), message: String(err), type: 'error' });
            return null;
        }
    };

    const saveToServers = async () => {
        // If editing an existing profile (and not creating a copy), name/saveConnection might be implicit
        if (!protocol) return;

        // The overlay gate (overlaySaveBlocked): a set-once password whose
        // confirm disagrees (#322; a typo would lock the encrypted blobs
        // forever), an invalid or unresolved Overlays Remote Path (#369),
        // default-salt intent the backend would reject for entropy (#276), or
        // an rclone-crypt form recorded for one secret only. The button is
        // disabled in each state; this is defense-in-depth.
        if (overlaySaveBlocked) return;

        // #369: the Remote Path is editable with a bound overlay, but it must
        // still contain the pinned anchor. Saving it elsewhere would leave the
        // encrypted folder outside the session (the vault reads as empty).
        if (remotePathEscapesOverlay) return;

        // #128: saving a Quick Connect profile (typically to add the Filen API
        // key so a 2FA login is no longer needed) must cancel any pending
        // saved-secret 2FA auto-retry, otherwise the green bottom-right countdown
        // popup keeps ticking and fires a stale TOTP reconnect. The countdown
        // state lives in App; signal it to clear (connectToFtp already does the
        // same for a manual connect, #128 item E).
        window.dispatchEvent(new CustomEvent('aeroftp-cancel-totp-autoretry'));

        // The effect above labels the key when its digest arrives, which can be
        // after this click: the label and the key saved are the ones of the key
        // in the form now.
        const telnyxCredentials = protocol === 's3' && telnyxKeyOnly
            ? await telnyxFormCredentials(connectionParams.username, connectionParams.password)
            : null;
        const passwordToSave = telnyxCredentials?.password ?? connectionParams.password;
        const normalizedParams = protocol === 'mtp'
            ? {
                ...connectionParams,
                // host is a human label (model); connect uses deviceFingerprint, not host.
                server: connectionParams.server || mtpFingerprint?.model || connectionName || 'MTP device',
                port: 0,
                username: '',
                password: '',
                providerId: connectionParams.providerId || selectedProviderId || 'mtp-portable',
            }
            : {
                ...connectionParams,
                server: connectionParams.server || connectionProfileDefaults(protocol, connectionParams.providerId).server,
                port: connectionParams.port || connectionProfileDefaults(protocol, connectionParams.providerId).port,
                username: telnyxCredentials?.username || connectionParams.username || connectionProfileDefaults(protocol, connectionParams.providerId).username,
                providerId: connectionParams.providerId || connectionProfileDefaults(protocol, connectionParams.providerId).providerId,
            };

        // MTP save requires a fingerprint (from Detect or hydrated edit profile).
        if (protocol === 'mtp' && !mtpFingerprint?.canonical) return;

        const optionsToSave = canonicalOptionsForEdit(protocol === 'mega'
            ? normalizeMegaOptions(connectionParams.options)
            : connectionParams.options, protocol) as ProviderOptions;
        // Persist default tlsMode for FTP/FTPS so saved servers show correct badge
        if ((protocol === 'ftp' || protocol === 'ftps') && !optionsToSave.tlsMode) {
            optionsToSave.tlsMode = protocol === 'ftps' ? 'implicit' : 'explicit';
        }
        // TOTP 2FA codes are single-use and rotate every 30 seconds, so they
        // must never be stored in the saved profile. Re-using yesterday's code
        // tomorrow would always fail with "Wrong Two Factor Authentication
        // code" (issue #128). The user re-enters it on every reconnect, the
        // same way Filen / Internxt / MEGA web clients ask for it.
        if ('two_factor_code' in optionsToSave) {
            delete optionsToSave.two_factor_code;
        }
        // The one-time STS MFA token code is single-use too (issue #301): never
        // persist it; the user re-enters it on every reconnect.
        if ('roleMfaTokenCode' in optionsToSave) {
            delete optionsToSave.roleMfaTokenCode;
        }

        const profilesRead = await readProfilesForSave();
        if (!profilesRead) return;
        const { profiles: existingServers, userId: profilesUserId, revision: profilesRevision } = profilesRead;
        const credentials = createProfileCredentialJournal(invoke);

        if (editingProfileId) {
            if (!existingServers.some(s => s.id === editingProfileId)) {
                setGitHubAlert({ title: t('toast.saveFailed'), message: t('toast.serverNotFound'), type: 'error' });
                return;
            }
            // Requested 79: a Proton Drive profile switched between the API and
            // the CLI moves its saved paths to the other spelling of My Files.
            // The plan is confirmed before anything is written; a cancel saves
            // nothing and leaves the profile in its mode.
            let protonInitialPath: string | undefined;
            const storedProfile = existingServers.find((s) => s.id === editingProfileId);
            if (protocol === 'proton' && storedProfile?.protocol === 'proton') {
                const switched = await runProtonModeSwitch({
                    invoke,
                    confirm: (plan) => new Promise<boolean>((resolve) => {
                        setProtonSwitchPrompt({ name: storedProfile.name, plan, resolve });
                    }),
                    profileId: editingProfileId,
                    storedOptions: storedProfile.options,
                    storedInitialPath: storedProfile.initialPath,
                    formOptions: optionsToSave,
                    formInitialPath: quickConnectDirs.remoteDir,
                });
                if (switched.kind === 'stop') {
                    const reasons = switched.blockers ?? (switched.error ? [switched.error] : []);
                    if (reasons.length > 0) {
                        setGitHubAlert({ title: t('connection.protonSwitch.refused'), message: reasons.join('\n'), type: 'error' });
                    }
                    return;
                }
                if (switched.kind === 'switched') protonInitialPath = switched.initialPath;
            }
            const credentialStored = await tryStoreCredential(`server_${editingProfileId}`, passwordToSave, credentials.write);
            const prevProfile = existingServers.find((s) => s.id === editingProfileId);
            const filenKeyStored = await stashFilenApiKey(editingProfileId, optionsToSave, prevProfile?.hasStoredFilenApiKey, credentials.write);
            // #389: `server_<id>` holds the password of the profile's active mode
            // and is what Connect reads, so a now-blank field is an explicit
            // "remove the saved password" ONLY when a non-empty password was shown
            // for this mode and the user cleared it (editHydratedPasswordRef). That
            // guard excludes a passwordless mode (Filen API) and an in-flight
            // hydration, so clearing a WebDAV password finally persists (it used to
            // be silently kept, so a saved password could never be removed) without
            // wiping a mode group's primary credential (would regress #215). Mirrors
            // the Filen API key removal (#128 / #215).
            const passwordExplicitlyCleared = !credentialStored
                && !!editHydratedPasswordRef.current
                && protocol !== 'mtp';
            if (passwordExplicitlyCleared) {
                try {
                    await credentials.write(`server_${editingProfileId}`, null);
                } catch (err) {
                    console.error('Failed to delete server credential:', err);
                }
            }
            const editedName = connectionName || prevProfile?.name || normalizedParams.server || protocol;
            const duplicate = findDuplicateProfile(
                existingServers,
                editedName,
                normalizedParams.server,
                normalizedParams.username,
                editingProfileId,
            );

            const aeroFieldsEdit = await aeroCryptOverlayFields(editingProfileId, prevProfile?.hasStoredAeroCryptPassword, prevProfile?.hasStoredAeroCryptSalt, prevProfile?.hasStoredAeroCryptKeyfilePath, credentials.write);
            const savedPortEdit = protocol === 'mtp' ? 0 : (normalizedParams.port || getDefaultPort(protocol));
            const updatedServers = existingServers.map((s: ServerProfile) => {
                if (s.id === editingProfileId) {
                    return {
                        ...s,
                        name: editedName,
                        host: normalizedParams.server,
                        port: savedPortEdit,
                        username: protocol === 'mtp' ? '' : normalizedParams.username,
                        hasStoredCredential: protocol === 'mtp'
                            ? false
                            : (credentialStored || (s.hasStoredCredential && !passwordToSave && !passwordExplicitlyCleared)),
                        hasStoredFilenApiKey: filenKeyStored,
                        protocol: protocol as ProviderType,
                        options: protocol === 'mtp' ? undefined : optionsToSave,
                        initialPath: protonInitialPath ?? quickConnectDirs.remoteDir,
                        localInitialPath: quickConnectDirs.localDir,
                        persistModeCredentials: protocol === 'mtp' ? false : (persistModeCredentials && inModeGroup),
                        // Swift decides its id from the auth URL and nothing
                        // else, ahead of the stored id: editing a Blomp profile
                        // into a private OpenStack must not carry Blomp's
                        // cleartext exemption across, and editing it back must
                        // restore it.
                        providerId: protocol === 'swift'
                            ? (isBlompAuthUrl(connectionParams.server) ? 'blomp' : undefined)
                            : (selectedProviderId
                                || storedPresetForSave(s.providerId, protocol, (id) => getProviderById(id)?.protocol)
                                || (protocol === 'mtp' ? (connectionParams.providerId || 'mtp-portable')
                                    : protocol === 'mega' ? 'mega'
                                    : undefined)),
                        customIconUrl: customIconForSave,
                        ...(protocol === 'mtp' && mtpFingerprint ? { deviceFingerprint: mtpFingerprint } : {}),
                        ...(protocol === 'mtp' ? {} : aeroFieldsEdit),
                    };
                }
                return s;
            });

            const storedServers = await persistProfilesForSave(updatedServers, credentials, profilesUserId, profilesRevision);
            if (!storedServers) return;
            if (duplicate) {
                // The duplicate is recorded in the Activity Log only. A blocking/
                // flashing alert on save was pure friction (it appeared for a flash
                // during a legitimate save, e.g. duplicating + re-pathing a profile).
                // The profile ids, never the storage key: it can carry digits
                // read from a query of the host, which may be a credential.
                logActivity(
                    'PROFILE_DUPLICATE',
                    `Duplicate profile detected: "${editedName}" overlaps with "${duplicate.name}"`,
                    'success',
                    `profileId=${editingProfileId} duplicateOf=${duplicate.id}`,
                );
            }
            // The caller keeps the editor open: a retry updates this same profile.
            if (!(await syncPersistedModeCredentials(editingProfileId))) return false;
            setSavedServersUpdate(Date.now());
            const savedServer = storedServers.find((s) => s.id === editingProfileId);
            if (savedServer) {
                logActivity(
                    'PROFILE_SAVE',
                    `Profile updated: "${savedServer.name}"`,
                    'success',
                    `profileId=${savedServer.id}`,
                );
                // MU-7: not awaited, the warning never holds up the save.
                void warnIfSavedByOtherAccount(savedServer, prevProfile, t, logActivity);
            }
        } else if (saveConnection) {
            const newId = `srv_${Date.now()}_${Math.random().toString(36).slice(2, 11)}`;
            const credentialStored = await tryStoreCredential(`server_${newId}`, passwordToSave, credentials.write);
            const filenKeyStored = await stashFilenApiKey(newId, optionsToSave, undefined, credentials.write);
            const newName = connectionName || normalizedParams.server || protocol;
            const duplicate = findDuplicateProfile(
                existingServers,
                newName,
                normalizedParams.server,
                normalizedParams.username,
                null,
            );

            const aeroFieldsNew = protocol === 'mtp' ? {} : await aeroCryptOverlayFields(newId, undefined, undefined, undefined, credentials.write);
            const newServer: ServerProfile = {
                id: newId,
                name: newName,
                host: normalizedParams.server,
                port: protocol === 'mtp' ? 0 : (normalizedParams.port || getDefaultPort(protocol)),
                username: protocol === 'mtp' ? '' : normalizedParams.username,
                hasStoredCredential: protocol === 'mtp' ? false : credentialStored,
                hasStoredFilenApiKey: filenKeyStored,
                protocol: protocol as ProviderType,
                initialPath: quickConnectDirs.remoteDir,
                localInitialPath: quickConnectDirs.localDir,
                options: protocol === 'mtp' ? undefined : optionsToSave,
                persistModeCredentials: protocol === 'mtp' ? false : (persistModeCredentials && inModeGroup),
                providerId: protocol === 'swift'
                    ? (isBlompAuthUrl(connectionParams.server) ? 'blomp' : undefined)
                    : (selectedProviderId
                        || (protocol === 'mtp' ? (connectionParams.providerId || 'mtp-portable')
                            : protocol === 'mega' ? 'mega'
                            : undefined)),
                customIconUrl: customIconForSave,
                ...(protocol === 'mtp' && mtpFingerprint ? { deviceFingerprint: mtpFingerprint } : {}),
                ...aeroFieldsNew,
            };

            const newServers = [...existingServers, newServer];
            const storedServers = await persistProfilesForSave(newServers, credentials, profilesUserId, profilesRevision);
            if (!storedServers) return;
            if (duplicate) {
                // Activity-Log only (no flashing alert on save); see the edit path.
                // The profile ids, never the storage key: it can carry digits
                // read from a query of the host, which may be a credential.
                logActivity(
                    'PROFILE_DUPLICATE',
                    `Duplicate profile detected: "${newName}" overlaps with "${duplicate.name}"`,
                    'success',
                    `profileId=${newId} duplicateOf=${duplicate.id}`,
                );
            }
            await syncPersistedModeCredentials(newId);
            setSavedServersUpdate(Date.now());
            const savedServer = storedServers.find((s) => s.id === newId) ?? newServer;
            logActivity(
                'PROFILE_SAVE',
                `Profile saved: "${savedServer.name}"`,
                'success',
                `profileId=${savedServer.id}`,
            );
            void warnIfSavedByOtherAccount(savedServer, undefined, t, logActivity);
        }
        return true;
    };

    // True when this provider/protocol ships a built-in preset logo (Filen,
    // OneDrive, ...). The icon picker is shown for every Quick Connect page now,
    // but preset providers are restricted to the custom-icons library so they
    // cannot be assigned a *different* provider's logo (#270). The protocol
    // keys in PROVIDER_LOGOS (s3/webdav/swift) are display glyphs, not presets:
    // generic profiles keep the Shipped catalog in the picker.
    const profileIconProviderKey = resolveProfileIconKey(protocol, selectedProviderId, connectionParams.server);
    const hasProviderLogoForSave = hasPresetLogoRestriction(protocol, selectedProviderId, connectionParams.server);

    const renderIconPicker = () => {
        const proto = connectionParams.protocol || 'ftp';
        const PresetLogo = PROVIDER_LOGOS[profileIconProviderKey];
        const hasIcon = !!customIconForSave || !!faviconForSave || !!PresetLogo;
        const letter = (connectionName || connectionParams.server || '?').charAt(0).toUpperCase();
        return (
            <div className="mt-2">
                <label className="block text-xs font-medium text-gray-500 mb-1">{t('settings.serverIcon')}</label>
                <div className="flex items-start gap-3">
                    <div className="flex items-center gap-3 flex-1">
                        <div className={`w-10 h-10 shrink-0 rounded-lg flex items-center justify-center ${hasIcon ? 'bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500' : `bg-gradient-to-br ${PROTOCOL_COLORS[proto] || PROTOCOL_COLORS.ftp} text-white`}`}>
                            {customIconForSave ? (
                                <img src={customIconForSave} alt="" className="w-6 h-6 rounded object-contain" />
                            ) : faviconForSave ? (
                                <img src={faviconForSave} alt="" className="w-6 h-6 rounded object-contain" />
                            ) : PresetLogo ? (
                                <PresetLogo size={24} />
                            ) : (
                                <span className="font-bold text-sm">{letter}</span>
                            )}
                        </div>
                        <button
                            type="button"
                            onClick={() => setShowIconPicker(true)}
                            className="px-3 py-1.5 text-xs font-medium rounded-lg bg-gray-100 dark:bg-gray-700 hover:bg-gray-200 dark:hover:bg-gray-600 border border-gray-300 dark:border-gray-600 transition-colors flex items-center gap-1.5"
                        >
                            <Image size={12} />
                            {t('settings.chooseIcon')}
                        </button>
                        {customIconForSave && (
                            <button
                                type="button"
                                onClick={() => setCustomIconForSave(undefined)}
                                className="p-1.5 text-xs rounded-lg hover:bg-red-100 dark:hover:bg-red-900/30 text-red-500 transition-colors"
                                title={t('settings.removeIcon')}
                            >
                                <X size={14} />
                            </button>
                        )}
                    </div>
                    <div className="flex items-start gap-1 text-gray-400 dark:text-gray-500 text-xs max-w-[180px] pt-1">
                        <Info size={12} className="shrink-0 mt-0.5" />
                        <span>{t('settings.iconAutoDetectHint')}</span>
                    </div>
                </div>
            </div>
        );
    };

    // #215 (Ehud redesign): compact profile icon as a clickable avatar, used in
    // the two-column forms where the icon sits immediately left of the name.
    const renderProfileIconButton = () => {
        const proto = connectionParams.protocol || 'ftp';
        const PresetLogo = PROVIDER_LOGOS[profileIconProviderKey];
        const hasIcon = !!customIconForSave || !!faviconForSave || !!PresetLogo;
        const letter = (connectionName || connectionParams.server || '?').charAt(0).toUpperCase();
        return (
            <button
                type="button"
                onClick={() => setShowIconPicker(true)}
                title={t('settings.chooseIcon')}
                className={`w-10 h-10 shrink-0 rounded-lg flex items-center justify-center transition-colors hover:ring-2 hover:ring-blue-500/40 ${hasIcon ? 'bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500' : `bg-gradient-to-br ${PROTOCOL_COLORS[proto] || PROTOCOL_COLORS.ftp} text-white`}`}
            >
                {customIconForSave ? (
                    <img src={customIconForSave} alt="" className="w-6 h-6 rounded object-contain" />
                ) : faviconForSave ? (
                    <img src={faviconForSave} alt="" className="w-6 h-6 rounded object-contain" />
                ) : PresetLogo ? (
                    <PresetLogo size={24} />
                ) : (
                    <span className="font-bold text-sm">{letter}</span>
                )}
            </button>
        );
    };

    // While a save runs, the form takes no key and no click: it writes the
    // values it started with, and what was typed meanwhile would be lost. The
    // questions a save asks are drawn outside of it. One save at a time: a
    // second one, which `inert` does not stop when the click is ours, does nothing.
    const formBodyRef = useRef<HTMLDivElement>(null);
    const savingRef = useRef(false);
    const whileSaving = async <T,>(save: () => Promise<T>): Promise<T | undefined> => {
        if (savingRef.current) return undefined;
        savingRef.current = true;
        const body = formBodyRef.current;
        body?.setAttribute('inert', '');
        try {
            return await save();
        } finally {
            savingRef.current = false;
            body?.removeAttribute('inert');
        }
    };

    // The main action button saves a profile; otherwise it only connects.
    const savesProfile = !!editingProfileId || saveConnection;

    // Handle the main action button
    const handleConnectAndSave = async () => {
        // #215 follow-up: a local-bridge mode whose helper app is confidently
        // not installed (🔴) cannot connect. Defense-in-depth beyond the
        // disabled button.
        if (bridgeSaveBlocked) return;
        // Store PAT in vault for future connections (if GitHub PAT mode)
        if (connectionParams.options?.githubAuthMode === 'pat' && connectionParams.password) {
            invoke('github_store_pat', { pat: connectionParams.password }).catch(reportSecretNotSaved);
        }

        if (editingProfileId) {
            // Edit mode: save changes and reset form
            if (!(await whileSaving(saveToServers))) return;
            endEditSession();
            setConnectionName('');
            setSaveConnection(false);
            setPersistModeCredentials(false);
            modeCredentialSnapshotsRef.current = {};
            setMtpDevices([]);
            setMtpSelectedDeviceId(null);
            setMtpFingerprint(undefined);
            setMtpDetectError(null);
            loadConnectionParams({ server: '', username: '', password: '' });
            onQuickConnectDirsChange({ remoteDir: '', localDir: '' });
            onFormSaved?.();
        } else if (saveConnection) {
            // Save mode: only save, user connects from saved servers list
            if (!(await whileSaving(saveToServers))) return;
            setConnectionName('');
            setSaveConnection(false);
            setPersistModeCredentials(false);
            modeCredentialSnapshotsRef.current = {};
            setMtpDevices([]);
            setMtpSelectedDeviceId(null);
            setMtpFingerprint(undefined);
            setMtpDetectError(null);
            loadConnectionParams({ server: '', username: '', password: '' });
            onQuickConnectDirsChange({ remoteDir: '', localDir: '' });
            onFormSaved?.();
        } else {
            // Connect mode: just connect without saving
            onConnect();
        }
    };

    // Persist a name / local-path (and remote path / icon) edit to an existing
    // OAuth or API profile WITHOUT re-running the OAuth sign-in. The shared footer
    // Save is hidden for OAuth providers (renderRightColumn hideSaveButton), so
    // without this the only way to save a rename was to sign in again. Mirrors the
    // OAuth-shaped merge in the sign-in success handler (keeps host/username from
    // the stored profile, never clobbers them from empty connectionParams) but
    // does not connect.
    const handleOAuthMetadataSave = async () => {
        if (!editingProfileId) return;
        // #369: same anchor-escape rule as the primary save path. Without it
        // this metadata save could persist a Remote Path that leaves the
        // pinned overlay anchor outside the session (the vault reads as
        // empty). The footer Save is disabled in that state; defense-in-depth.
        if (remotePathEscapesOverlay) return;
        // This Save also persists overlay edits now (oauthEditHasChanges sees
        // them), so it applies the overlay gate every save path applies.
        if (overlaySaveBlocked) return;
        // A read-modify-write: the strict read refuses a vault it could not
        // reach instead of answering [], which would read as "not found".
        let existingServers: ServerProfile[];
        let profilesUserId: number | undefined;
        let profilesRevision: string | undefined;
        try {
            ({ profiles: existingServers, userId: profilesUserId, revision: profilesRevision } = await readSavedServerProfilesForWrite());
        } catch (err) {
            logger.warn('Saved profiles could not be read for the OAuth edit Save', err);
            setGitHubAlert({ title: t('toast.saveFailed'), message: String(err), type: 'error' });
            return;
        }
        const prevProfile = existingServers.find((s) => s.id === editingProfileId);
        if (!prevProfile) {
            setGitHubAlert({ title: t('toast.saveFailed'), message: t('toast.serverNotFound'), type: 'error' });
            return;
        }
        const credentials = createProfileCredentialJournal(invoke);
        const saveName = connectionName || prevProfile.name;
        const overlayFields = await aeroCryptOverlayFields(
            editingProfileId,
            prevProfile.hasStoredAeroCryptPassword,
            prevProfile.hasStoredAeroCryptSalt,
            prevProfile.hasStoredAeroCryptKeyfilePath,
            credentials.write,
        );
        const updated = existingServers.map((s) =>
            s.id === editingProfileId
                ? {
                    ...s,
                    name: saveName || s.name,
                    initialPath: quickConnectDirs.remoteDir,
                    localInitialPath: quickConnectDirs.localDir,
                    customIconUrl: customIconForSave,
                    ...overlayFields,
                }
                : s,
        );
        // A failed write keeps the editor open with the edits, and logs no
        // "Profile updated".
        let stored: ServerProfile[];
        try {
            credentials.assertReady();
            stored = await storeSavedServerProfiles(updated, false, profilesUserId, profilesRevision);
            credentials.commit();
        } catch (err) {
            try {
                await credentials.rollback();
            } catch (restoreError) {
                logger.warn('OAuth profile credential restoration failed', restoreError);
                setGitHubAlert({ title: t('toast.saveFailed'), message: `${String(err)}; ${String(restoreError)}`, type: 'error' });
                return;
            }
            logger.warn('Saved profiles could not be written for the OAuth edit Save', err);
            setGitHubAlert({ title: t('toast.saveFailed'), message: String(err), type: 'error' });
            return;
        }
        setSavedServersUpdate(Date.now());
        const savedServer = stored.find((s) => s.id === editingProfileId);
        if (savedServer) {
            logActivity(
                'PROFILE_SAVE',
                `Profile updated: "${savedServer.name}"`,
                'success',
                `profileId=${savedServer.id}`,
            );
        }
        // Close the IntroHub form tab after saving (the renamed profile shows in My
        // Servers); on the main screen there is no tab, so exit edit and confirm.
        if (onFormSaved) {
            onFormSaved();
        } else {
            handleCancelEdit();
            setGitHubAlert({
                title: t('common.save'),
                // As stored: " (1)" when another profile holds the name.
                message: savedServer?.name ?? saveName,
                type: 'info',
            });
        }
    };

    // Cancel an edit: discard form state and close the IntroHub form tab (or
    // just exit edit mode on the main screen). Shared by every Cancel Editing
    // control, including the one paired with the OAuth/API edit-mode Save.
    const handleCancelEditAndClose = () => {
        handleCancelEdit();
        onFormSaved?.();
    };

    // Whether the OAuth/API edit form has an unsaved change to a metadata field
    // (name, local path, remote path, icon) relative to the stored profile. Used
    // to keep the edit-mode Save button disabled until something actually changed.
    // An empty connection name means "keep the stored name", so it is not a change.
    //
    // #369: the overlay settings count too. They were left out, so changing only
    // a Crypt setting on an OAuth profile left Save greyed out and the only way
    // to persist it was to sign in again, which is what this Save exists to avoid.
    const oauthEditHasChanges = (): boolean => {
        if (!editingProfileId) return false;
        // The stored profile, or the one this edit was opened with when the
        // list has not loaded (a failed vault read must not lock Save).
        const ep = savedProfiles.find((s) => s.id === editingProfileId)
            ?? (editingProfile?.id === editingProfileId ? editingProfile : undefined);
        if (!ep) return false;
        return (
            (connectionName || ep.name) !== ep.name ||
            (quickConnectDirs.localDir || '') !== (ep.localInitialPath || '') ||
            (quickConnectDirs.remoteDir || '') !== (ep.initialPath || '') ||
            customIconForSave !== ep.customIconUrl ||
            overlayEditDiffers(
                {
                    enabled: aeroCryptEnabled,
                    eligible: overlayEligible,
                    kind: aeroCryptKind,
                    withHeader: aeroCryptWithHeader,
                    useDefaultSalt: effectiveUseDefaultSalt,
                    filenameEncryption: aeroCryptFilenameEnc,
                    directoryNameEncryption: aeroCryptDirNameEnc,
                    overlaysRemotePath,
                    remoteDir: quickConnectDirs.remoteDir || '',
                    protocol,
                    password: aeroCryptPassword,
                    salt: aeroCryptSalt,
                    keyfilePath: aeroCryptKeyfilePath,
                    passwordForm: aeroCryptPasswordForm,
                    saltForm: aeroCryptSaltForm,
                },
                {
                    binding: ep.aeroCryptOverlay,
                    remotePath: ep.initialPath || '',
                    hydratedKeyfilePath: editHydratedKeyfilePathRef.current,
                    secretForms: cryptSecretForms(ep),
                },
            )
        );
    };

    const handleSaveAsNew = async () => {
        if (!protocol || !editingProfileId) return;
        // #369: same anchor-escape rule as the primary save path. The copy
        // carries the overlay binding to the new id, so persisting a Remote
        // Path that leaves the pinned anchor outside would duplicate the
        // profile straight into the orphaned state. Defense-in-depth behind
        // the disabled button.
        if (remotePathEscapesOverlay) return;
        if (overlaySaveBlocked) return;
        // Validate name is different
        const profilesRead = await readProfilesForSave();
        if (!profilesRead) return;
        const { profiles: existingServers, userId: profilesUserId, revision: profilesRevision } = profilesRead;
        const credentials = createProfileCredentialJournal(invoke);
        const originalServer = existingServers.find((s: ServerProfile) => s.id === editingProfileId);
        if (!originalServer) {
            setGitHubAlert({ title: t('toast.saveFailed'), message: t('toast.serverNotFound'), type: 'error' });
            return;
        }
        const newName = connectionName || connectionParams.server || protocol;
        // When the operator switched mode in edit (issue #215), the new
        // profile is materially different (Native API vs WebDAV vs ...),
        // so reusing the same display name is fine: skip the "(Copy)" auto
        // suffix to keep the list readable. Otherwise (plain duplicate of
        // the SAME mode), append "(Copy)" so the two rows are
        // distinguishable.
        const targetMode = modeChanged ? targetModeLabel : '';
        const shouldSuffixCopy = !!originalServer && newName === originalServer.name && !modeChanged;
        if (shouldSuffixCopy) {
            // Auto-append "(Copy)" if user didn't change the name
            setConnectionName(`${newName} (${t('common.copy')})`);
        }
        const finalName = shouldSuffixCopy
            ? `${newName} (${t('common.copy')})`
            : (modeChanged && originalServer && newName === originalServer.name && targetMode
                ? `${newName} (${targetMode})`
                : newName);

        const normalizedParams = protocol === 'uploadcare'
            ? { ...connectionParams, server: connectionParams.server || 'api.uploadcare.com', port: connectionParams.port || 443, providerId: connectionParams.providerId || 'uploadcare' }
            : protocol === 'imagekit'
            ? { ...connectionParams, server: connectionParams.server || 'api.imagekit.io', port: connectionParams.port || 443, providerId: connectionParams.providerId || 'imagekit' }
            : protocol === 'cloudinary'
            ? { ...connectionParams, server: connectionParams.server || 'api.cloudinary.com', port: connectionParams.port || 443, providerId: connectionParams.providerId || 'cloudinary' }
            : protocol === 'filelu'
            ? { ...connectionParams, server: connectionParams.server || 'filelu.com', username: connectionParams.username || 'api-key', port: connectionParams.port || 443 }
            : protocol === 'dosya'
            ? { ...connectionParams, server: 'api.dosya.dev', username: connectionParams.username || 'api-key', port: 443, providerId: connectionParams.providerId || 'dosya' }
            : protocol === 'opendrive'
                ? { ...connectionParams, server: connectionParams.server || 'dev.opendrive.com', port: connectionParams.port || 443 }
            : protocol === 'github' || protocol === 'gitlab'
                ? { ...connectionParams, server: connectionParams.server || '', port: connectionParams.port || 443 }
            : protocol === 'backblaze'
                ? { ...connectionParams, server: connectionParams.server || 'api.backblazeb2.com', port: connectionParams.port || 443 }
            : selectedProvider?.defaults?.server && !connectionParams.server
                ? { ...connectionParams, server: selectedProvider.defaults.server, port: connectionParams.port || selectedProvider.defaults.port || getDefaultPort(protocol) }
            : connectionParams;

        const optionsToSave = protocol === 'mega'
            ? normalizeMegaOptions(connectionParams.options)
            : { ...connectionParams.options };
        // Same TOTP-strip rule as the primary save path: never persist the
        // single-use 2FA code (issue #128).
        if ('two_factor_code' in optionsToSave) {
            delete optionsToSave.two_factor_code;
        }
        // Single-use STS MFA token code is never persisted (issue #301).
        if ('roleMfaTokenCode' in optionsToSave) {
            delete optionsToSave.roleMfaTokenCode;
        }

        // Requested 79: a copy into the other Proton Drive client keeps the
        // same folder in that client's spelling of My Files. A folder with no
        // equivalent there is kept as it is, and the editor says so.
        let copyInitialPath = quickConnectDirs.remoteDir;
        if (protocol === 'proton' && originalServer?.protocol === 'proton') {
            const from = protonModeOf(originalServer.options);
            const to = protonModeOf(optionsToSave);
            if (from !== to && copyInitialPath === (originalServer.initialPath ?? '')) {
                const translated = await invoke<string | null>('proton_translate_path', { path: copyInitialPath, from, to })
                    .catch(() => copyInitialPath);
                if (translated === null) {
                    setGitHubAlert({
                        title: t('connection.protonSwitch.copyKeptTitle'),
                        message: t('connection.protonSwitch.copyKept', { path: copyInitialPath, mode: to === 'native' ? 'API' : 'CLI' }),
                        type: 'info',
                    });
                } else {
                    copyInitialPath = translated;
                }
            }
        }

        const newId = `srv_${Date.now()}_${Math.random().toString(36).slice(2, 11)}`;
        const credentialStored = await tryStoreCredential(`server_${newId}`, connectionParams.password, credentials.write);
        const filenKeyStored = await stashFilenApiKey(newId, optionsToSave, undefined, credentials.write);
        // #385: carry the crypt overlay secrets from the edited profile to the
        // new id so the converted/duplicated profile can auto-unlock its overlay.
        const migratedCrypt = aeroCryptEnabled
            ? await migrateCryptCredentials(editingProfileId, newId, credentials.write)
            : { hadStored: false, hadStoredSalt: false, hadStoredKeyfile: false };
        const aeroFields = await aeroCryptOverlayFields(newId, migratedCrypt.hadStored, migratedCrypt.hadStoredSalt, migratedCrypt.hadStoredKeyfile, credentials.write);
        // Carry-over from the original profile when present: visual color
        // tag + favicon (sort position is handled by the insert index
        // below). Custom icon URL is already in component state via
        // `customIconForSave`, set in handleEdit.
        const newServer: ServerProfile = {
            id: newId,
            name: finalName,
            host: normalizedParams.server,
            port: normalizedParams.port || getDefaultPort(protocol),
            username: normalizedParams.username,
            hasStoredCredential: credentialStored,
            hasStoredFilenApiKey: filenKeyStored,
            protocol: protocol as ProviderType,
            initialPath: copyInitialPath,
            localInitialPath: quickConnectDirs.localDir,
            options: optionsToSave,
            providerId: selectedProviderId || undefined,
            customIconUrl: customIconForSave,
            color: originalServer?.color,
            faviconUrl: faviconForSave || originalServer?.faviconUrl,
            // Carry the cached storage quota across a mode switch (issue #215):
            // every mode of a provider group points at the same account/storage,
            // so the usage + capacity stats stay valid until the next refresh.
            lastQuota: originalServer?.lastQuota,
            // Keep the per-protocol credential opt-in on the duplicate too, so
            // the checkbox state survives Save-as-new (issue #215, Ehud).
            persistModeCredentials: persistModeCredentials && inModeGroup,
            ...aeroFields,
        };

        // Issue #215: when the user switched mode in edit, insert
        // immediately AFTER the original profile (visual grouping). For a
        // plain duplicate of the same mode, append at the end (legacy
        // behavior).
        const newServers = [...existingServers];
        if (modeChanged) {
            const originalIdx = existingServers.findIndex(s => s.id === editingProfileId);
            const insertIdx = originalIdx >= 0 ? originalIdx + 1 : existingServers.length;
            newServers.splice(insertIdx, 0, newServer);
        } else {
            newServers.push(newServer);
        }
        const storedServers = await persistProfilesForSave(newServers, credentials, profilesUserId, profilesRevision);
        if (!storedServers) return;
        // Persist the duplicate's own per-mode credential snapshots (issue
        // #215): the original keeps its own, so this only writes the new id.
        await syncPersistedModeCredentials(newId);
        // On a mode switch the copy is the same account, so carry the ⭐
        // favourite flag onto it too (issue #215). Keep the original starred as
        // well (removeOld=false): a duplicate leaves both rows in the list.
        if (modeChanged && originalServer) {
            await carryFavoriteServer(originalServer.id, newId, false);
            await carryServerGroups(originalServer.id, newId, false);
        }
        setSavedServersUpdate(Date.now());
        // MU-7: compared with the original, so a copy of the same account
        // says nothing new and a copy re-pointed elsewhere is probed.
        void warnIfSavedByOtherAccount(storedServers.find((s) => s.id === newServer.id) ?? newServer, originalServer, t, logActivity);

        // Reset form
        endEditSession();
        setConnectionName('');
        setSaveConnection(false);
        loadConnectionParams({ server: '', username: '', password: '' });
        onQuickConnectDirsChange({ remoteDir: '', localDir: '' });
        onFormSaved?.();
    };

    // Issue #215: "Convert profile to <mode>" — when the user is editing
    // a saved profile and switched to a different mode of the SAME
    // provider group (e.g. Koofr WebDAV -> Koofr Native API), this
    // creates the new-mode profile and removes the original, keeping the
    // original's sort position. An Undo toast restores the snapshot for
    // 10 seconds.
    const handleConvertMode = async () => {
        if (!protocol || !editingProfileId || !modeChanged) return;
        // #369: same anchor-escape rule as the primary save path. The converted
        // profile carries the overlay binding to the new id, so it must not be
        // persisted with a Remote Path that leaves the pinned anchor outside.
        // Defense-in-depth behind the disabled button.
        if (remotePathEscapesOverlay) return;
        if (overlaySaveBlocked) return;
        // Same guard as the disabled Convert button: a mode that needs its own
        // key never replaces a working profile with an empty credential.
        if (!connectionParams.password && modeConvertNeedsPassword(protocol, activeProviderId, connectionParams.password, connectionParams.options?.private_key_path)) {
            setGitHubAlert({ title: t('toast.saveFailed'), message: t('settings.passwordRequired'), type: 'error' });
            return;
        }

        const profilesRead = await readProfilesForSave();
        if (!profilesRead) return;
        const { profiles: existingServers, userId: profilesUserId, revision: profilesRevision } = profilesRead;
        const credentials = createProfileCredentialJournal(invoke);
        const originalIdx = existingServers.findIndex(s => s.id === editingProfileId);
        const originalServer = originalIdx >= 0 ? existingServers[originalIdx] : null;
        if (!originalServer) {
            setGitHubAlert({ title: t('toast.saveFailed'), message: t('toast.serverNotFound'), type: 'error' });
            return;
        }

        // For Undo: the profile as it was, without the list around it
        const originalSnapshot = { ...originalServer };
        const previousMode = originalEditMode?.protocol || originalServer.protocol;

        // Same normalization rules as handleSaveAsNew so converted
        // profiles end up with sensible host/port defaults for providers
        // that fill them implicitly (Uploadcare / ImageKit / Cloudinary /
        // FileLu / OpenDrive / GitHub / Backblaze) or via the registry
        // preset defaults.
        const normalizedParams = protocol === 'uploadcare'
            ? { ...connectionParams, server: connectionParams.server || 'api.uploadcare.com', port: connectionParams.port || 443, providerId: connectionParams.providerId || 'uploadcare' }
            : protocol === 'imagekit'
            ? { ...connectionParams, server: connectionParams.server || 'api.imagekit.io', port: connectionParams.port || 443, providerId: connectionParams.providerId || 'imagekit' }
            : protocol === 'cloudinary'
            ? { ...connectionParams, server: connectionParams.server || 'api.cloudinary.com', port: connectionParams.port || 443, providerId: connectionParams.providerId || 'cloudinary' }
            : protocol === 'filelu'
            ? { ...connectionParams, server: connectionParams.server || 'filelu.com', username: connectionParams.username || 'api-key', port: connectionParams.port || 443 }
            : protocol === 'dosya'
            ? { ...connectionParams, server: 'api.dosya.dev', username: connectionParams.username || 'api-key', port: 443, providerId: connectionParams.providerId || 'dosya' }
            : protocol === 'opendrive'
                ? { ...connectionParams, server: connectionParams.server || 'dev.opendrive.com', port: connectionParams.port || 443 }
            : protocol === 'github' || protocol === 'gitlab'
                ? { ...connectionParams, server: connectionParams.server || '', port: connectionParams.port || 443 }
            : protocol === 'backblaze'
                ? { ...connectionParams, server: connectionParams.server || 'api.backblazeb2.com', port: connectionParams.port || 443 }
            : selectedProvider?.defaults?.server && !connectionParams.server
                ? { ...connectionParams, server: selectedProvider.defaults.server, port: connectionParams.port || selectedProvider.defaults.port || getDefaultPort(protocol) }
            : connectionParams;

        const optionsToSave = protocol === 'mega'
            ? normalizeMegaOptions(connectionParams.options)
            : { ...connectionParams.options };
        if ('two_factor_code' in optionsToSave) {
            delete optionsToSave.two_factor_code;
        }
        // Single-use STS MFA token code is never persisted (issue #301).
        if ('roleMfaTokenCode' in optionsToSave) {
            delete optionsToSave.roleMfaTokenCode;
        }

        const finalName = (connectionName || originalServer.name).trim() || originalServer.name;

        const newId = `srv_${Date.now()}_${Math.random().toString(36).slice(2, 11)}`;
        const credentialStored = await tryStoreCredential(`server_${newId}`, connectionParams.password, credentials.write);
        if (connectionParams.password && !credentialStored) {
            // Why the vault refused it, as the journal recorded it.
            let reason = '';
            try { credentials.assertReady(); } catch (err) { reason = String(err); }
            setGitHubAlert({ title: t('toast.saveFailed'), message: reason, type: 'error' });
            await credentials.rollback().catch((e: unknown) => logger.warn('Saved profile credential restoration failed', e));
            return;
        }
        const filenKeyStored = await stashFilenApiKey(newId, optionsToSave, undefined, credentials.write);
        // #385: carry the crypt overlay secrets from the edited profile to the
        // new id so the converted/duplicated profile can auto-unlock its overlay.
        const migratedCrypt = aeroCryptEnabled
            ? await migrateCryptCredentials(editingProfileId, newId, credentials.write)
            : { hadStored: false, hadStoredSalt: false, hadStoredKeyfile: false };
        const aeroFields = await aeroCryptOverlayFields(newId, migratedCrypt.hadStored, migratedCrypt.hadStoredSalt, migratedCrypt.hadStoredKeyfile, credentials.write);
        const newServer: ServerProfile = {
            id: newId,
            name: finalName,
            host: normalizedParams.server,
            port: normalizedParams.port || getDefaultPort(protocol),
            username: normalizedParams.username,
            hasStoredCredential: credentialStored,
            hasStoredFilenApiKey: filenKeyStored,
            protocol: protocol as ProviderType,
            initialPath: quickConnectDirs.remoteDir,
            localInitialPath: quickConnectDirs.localDir,
            options: optionsToSave,
            providerId: selectedProviderId || undefined,
            customIconUrl: customIconForSave,
            color: originalServer.color,
            faviconUrl: faviconForSave || originalServer.faviconUrl,
            // Carry the cached storage quota: a convert stays on the same
            // account/storage, so usage + capacity remain valid (issue #215).
            lastQuota: originalServer.lastQuota,
            // Carry the per-protocol credential opt-in across the convert
            // (issue #215, Ehud): the checkbox stayed ticked, so the converted
            // profile must keep remembering every protocol's credentials
            // instead of silently dropping the flag.
            persistModeCredentials: persistModeCredentials && inModeGroup,
            ...aeroFields,
        };

        // Replace in slot: remove original, insert new at the same index
        const newServers = [...existingServers];
        newServers.splice(originalIdx, 1, newServer);
        // Migrate the persisted per-mode credential snapshots from the old id to the
        // converted one (or clear them when the opt-in is off), so a later mode switch on
        // the converted profile restores without asking. Before the profile changes: if
        // it fails, the convert stops and the original still reaches its snapshots.
        if (!(await syncPersistedModeCredentials(newId))) {
            await deleteModeCredentials(newId);
            await credentials.rollback().catch((e: unknown) => logger.warn('Saved profile credential restoration failed', e));
            return;
        }
        const storedServers = await persistProfilesForSave(newServers, credentials, profilesUserId, profilesRevision);
        if (!storedServers) {
            await deleteModeCredentials(newId);
            return;
        }
        if (newId !== originalServer.id) {
            await deleteModeCredentials(originalServer.id);
        }
        // Move the ⭐ favourite flag from the deleted original to the new
        // profile (issue #215): convert replaces in place, so remove the old id.
        await carryFavoriteServer(originalServer.id, newId, true);
        await carryServerGroups(originalServer.id, newId, true);
        setSavedServersUpdate(Date.now());
        // MU-7: a convert stays on the same account, which the comparison
        // with the original skips; only a convert that lands on a different
        // account identity is probed.
        void warnIfSavedByOtherAccount(storedServers.find((s) => s.id === newServer.id) ?? newServer, originalServer, t, logActivity);

        // 10s Undo toast (via window event so we don't need to plumb a
        // toast handle through props; App.tsx listens for
        // `aeroftp-toast`).
        window.dispatchEvent(new CustomEvent('aeroftp-toast', {
            detail: {
                type: 'success',
                title: t('connection.profileConverted'),
                message: `${originalServer.name}: ${previousMode} → ${targetModeLabel}`,
                duration: 10000,
                action: {
                    label: t('connection.undo'),
                    onClick: async () => {
                        // Only what the convert changed goes back, into the list as
                        // it stands now: a profile saved since the convert stays.
                        const undoRead = await readProfilesForSave();
                        if (!undoRead) return;
                        const reverted = revertConvertedProfile(undoRead.profiles, newId, originalSnapshot);
                        if (!(await persistProfilesForSave(reverted, undefined, profilesUserId, undoRead.revision))) return;
                        // Drop the converted profile's per-mode credential
                        // snapshots so the discarded new id leaves nothing in
                        // the vault (issue #215).
                        await deleteModeCredentials(newId);
                        // Reverse the favourite move so the restored original
                        // keeps its ⭐ and the discarded new id doesn't dangle.
                        await carryFavoriteServer(newId, originalServer.id, true);
                        await carryServerGroups(newId, originalServer.id, true);
                        setSavedServersUpdate(Date.now());
                        window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                            detail: {
                                type: 'info',
                                title: t('connection.convertUndone'),
                                duration: 3000,
                            },
                        }));
                    },
                },
            },
        }));

        // Reset form
        endEditSession();
        setConnectionName('');
        setSaveConnection(false);
        loadConnectionParams({ server: '', username: '', password: '' });
        onQuickConnectDirsChange({ remoteDir: '', localDir: '' });
        onFormSaved?.();
    };

    const handleEdit = async (profile: ServerProfile) => {
        // Reset form FIRST to clear previous server's data immediately
        // This prevents stale data from showing when switching between servers
        // Drop any per-mode credential snapshots from a previous edit (#215).
        modeCredentialSnapshotsRef.current = {};
        setPersistModeCredentials(!!profile.persistModeCredentials);
        setEditingProfileId(profile.id);
        editingProfileIdRef.current = profile.id;
        setConnectionName(profile.name);
        setCustomIconForSave(profile.customIconUrl);
        setFaviconForSave(profile.faviconUrl);
        setSaveConnection(true); // Implied for editing
        setSelectedProviderId(profile.providerId || null);

        // Resolve endpoint and accountId from registry for S3 profiles
        let profileOptions = canonicalOptionsForEdit(profile.options, profile.protocol) as ProviderOptions;
        if (profile.protocol === 's3' && profile.providerId) {
            profileOptions = s3OptionsForEdit(profile.providerId, profileOptions, profile.host);
        }

        // Legacy-profile migration: when the saved profile has a
        // providerId pointing at a known registry preset whose protocol
        // value has since changed, trust the registry. This makes
        // ProtocolFields render the right fields and lets
        // ProviderModeTabs surface the provider chip strip in edit mode.
        // Filen native profiles have no providerId so they fall through
        // and keep their saved protocol as-is.
        // Native-API profiles keep their saved protocol: a WebDAV registry
        // preset sharing the providerId (Koofr/OpenDrive) must not flip the
        // edit form to WebDAV fields (issue #213).
        let effectiveProtocol = profile.protocol || 'ftp';
        if (profile.providerId && !isNativeApiProtocol(profile.protocol)) {
            const presetProtocol = getProviderById(profile.providerId)?.protocol;
            if (presetProtocol && presetProtocol !== effectiveProtocol) {
                effectiveProtocol = presetProtocol;
            }
        }

        // Snapshot the mode at edit-open time so we can detect mode-group
        // switches in the footer (issue #215).
        setOriginalEditMode({
            protocol: effectiveProtocol,
            providerId: profile.providerId,
        });

        // A Puter profile saved in the old token form shows the account in the
        // username field and saves back in the new form (owner, 2026-11-27).
        // Both form updates below (now and after the vaulted secret hydrates)
        // use this identity, so the conversion survives the hydration.
        const puterLegacy = legacyPuterProfileForEdit(profile.providerId, profile.host, profile.username);
        const editServer = puterLegacy?.server ?? profile.host;
        const editUsername = puterLegacy?.username ?? profile.username;

        // Immediately update form with new profile data (password empty initially)
        loadConnectionParams({
            server: editServer,
            port: profile.port,
            username: editUsername,
            password: profile.password || '', // Set immediately, will be updated if stored
            protocol: effectiveProtocol,
            providerId: profile.providerId,
            options: profileOptions
        });

        onQuickConnectDirsChange({
            remoteDir: profile.initialPath || '',
            localDir: profile.localInitialPath || ''
        });

        // P3: hydrate the AeroCrypt overlay binding into the form. The password
        // is never prefilled (it lives in the vault under aerocrypt_overlay_pw_<id>).
        const overlayBinding = profile.aeroCryptOverlay;
        setAeroCryptEnabled(!!overlayBinding?.enabled);
        // Open the overlays section in edit mode only when an overlay is bound;
        // otherwise it stays collapsed like on a fresh form (owner 2026-09-24).
        setOverlaysExpanded(!!overlayBinding?.enabled);
        // C-EDIT-GUARD: lock kind + credential edits when a binding already exists.
        setOverlayBindingLocked(!!overlayBinding?.enabled);
        // Only seed a kind when a binding already exists; a binding-less profile
        // starts unselected so the user must actively choose on enable.
        setAeroCryptKind(overlayBinding?.enabled ? (overlayBinding.kind === 'rclone-crypt' ? 'rclone-crypt' : 'aerocrypt') : null);
        setAeroCryptPassword('');
        setAeroCryptConfirm('');
        setRevealedCrypt({});
        setShowAeroCryptPassword(false);
        setShowAeroCryptSalt(false);
        setShowPassword(false);
        setShowFilenApiKey(false);
        // rclone-crypt interop options (P3.3b). Salt is never prefilled (vault).
        setAeroCryptSalt('');
        {
            const forms = hydratedSecretForms(profile);
            setAeroCryptPasswordForm(forms.password);
            setAeroCryptSaltForm(forms.salt);
        }
        setAeroCryptFilenameEnc(overlayBinding?.filenameEncryption || 'standard');
        setAeroCryptDirNameEnc(overlayBinding?.directoryNameEncryption ?? true);
        setAeroCryptWithHeader(!!overlayBinding?.withHeader);
        setAeroCryptDefaultSalt(!!overlayBinding?.useDefaultSalt);
        // P3 follow-up (#369): hydrate the pinned overlaysRemotePath, but only if
        // it differs from the profile's Remote Path; otherwise keep '' which means
        // "same as Remote Path" (so an unchanged profile round-trips unchanged).
        {
            const profileRemote = profile.initialPath || '';
            if (overlayBinding?.enabled) {
                // #369: with a bound overlay the anchor is materialized to its
                // effective absolute value instead of the '' that means "same as
                // Remote Path". The Remote Path is editable from here on, and a
                // blank anchor would silently follow it and orphan the encrypted
                // data; pinning it makes the anchor independent of that edit.
                // On SFTP and SCP a relative Remote Path is under the login folder.
                setOverlaysRemotePath(overlayBinding.remoteScope || loginRelativeForm(profileRemote, profile.protocol));
            } else {
                setOverlaysRemotePath('');
            }
            setOverlaysRemotePathError(null);
        }
        // Tier 1 keyfile PATH: a pointer, not a secret, so unlike the password
        // it IS hydrated for display and stays re-pointable (hydrated async
        // below, race-guarded like the other vault reads).
        setAeroCryptKeyfilePath('');
        editHydratedKeyfilePathRef.current = '';
        setKeyfileJustGenerated(false);
        setKeyfileError(null);

        // Then hydrate vaulted secrets (password + Filen API key) asynchronously.
        // Both reads target the same profile id; we resolve them up front and apply
        // ONE combined snapshot. onConnectionParamsChange is `setConnectionParams`
        // (a full-snapshot setter, not a functional updater), so two independent
        // setter calls would clobber each other — the second to resolve would drop
        // the first's value (issue #215).
        const targetProfileId = profile.id;
        let hydratedPassword = profile.password || '';
        let hydratedOptions = profileOptions;

        if (!profile.password && profile.hasStoredCredential) {
            try {
                const storedPassword = await invoke<string>('get_credential', { account: `server_${targetProfileId}` });
                if (storedPassword) hydratedPassword = storedPassword;
            } catch {
                // Credential not found, password stays empty
            }
        }

        // #215: reload the vaulted Filen API key into the form on edit so it
        // behaves like the password and the 2FA secret and survives switching to
        // WebDAV/S3 and back. #230 moved the key to filen_api_key_<id> and it was
        // previously only read back at connect time, never on edit — so the field
        // opened blank and the protocol-switch stash carried nothing.
        if (profile.hasStoredFilenApiKey) {
            try {
                const storedFilenKey = await invoke<string>('get_credential', { account: `filen_api_key_${targetProfileId}` });
                if (storedFilenKey) {
                    hydratedOptions = { ...hydratedOptions, filen_api_key: storedFilenKey };
                }
            } catch {
                // Key not retrievable: field stays blank, the stored-key hint still applies.
            }
        }

        // #389: record the password shown for the active mode so a later blank
        // Save can tell a deliberate removal from a passwordless mode. Guarded by
        // the same race as the apply below (user may switch profiles mid-fetch).
        if (editingProfileIdRef.current === targetProfileId) {
            editHydratedPasswordRef.current = hydratedPassword;
        }

        // Apply once, only if a secret actually hydrated and we're still editing
        // the same profile (guards the same race the password load always guarded:
        // the user may switch to another server mid-fetch).
        if (editingProfileIdRef.current === targetProfileId
            && (hydratedPassword !== (profile.password || '') || hydratedOptions !== profileOptions)) {
            loadConnectionParams({
                server: editServer,
                port: profile.port,
                username: editUsername,
                password: hydratedPassword,
                protocol: effectiveProtocol,
                providerId: profile.providerId,
                options: hydratedOptions,
            });
        }

        // Tier 1: hydrate the stored keyfile PATH for display (it is a pointer,
        // not a secret), so the operator can see and re-point it after an
        // import. Race-guarded like the password load above.
        if (profile.hasStoredAeroCryptKeyfilePath) {
            try {
                const storedKeyfile = await invoke<string>('get_credential', { account: `aerocrypt_overlay_keyfile_path_${targetProfileId}` });
                if (storedKeyfile && editingProfileIdRef.current === targetProfileId) {
                    setAeroCryptKeyfilePath(storedKeyfile);
                    editHydratedKeyfilePathRef.current = storedKeyfile;
                }
            } catch {
                // Path not retrievable: field stays blank, re-point as needed.
            }
        }

        // Issue #215: when the profile opted into persistent per-mode
        // credentials, hydrate the in-memory snapshot map from the vault so a
        // tab switch in handleProtocolChange restores each mode's saved
        // credentials. Race-guarded like the password load above.
        if (profile.persistModeCredentials) {
            try {
                const persisted = await loadModeCredentials(targetProfileId);
                if (editingProfileIdRef.current === targetProfileId) {
                    // Re-key any legacy-format snapshot so pre-rekey saves
                    // still restore on the first mode switch.
                    const group = findActiveModeGroup(profile.providerId, profile.protocol);
                    modeCredentialSnapshotsRef.current = migrateLegacyModeKeys(persisted, group);
                }
            } catch {
                // No persisted modes: in-session snapshots only.
            }
        }
    };

    const handleCancelEdit = () => {
        endEditSession();
        setConnectionName('');
        setCustomIconForSave(undefined);
        setFaviconForSave(undefined);
        setSaveConnection(false);
        setPersistModeCredentials(false);
        modeCredentialSnapshotsRef.current = {};
        // Reset params
        loadConnectionParams({ ...connectionParams, server: '', username: '', password: '', options: {} });
        onQuickConnectDirsChange({ remoteDir: '', localDir: '' });
    };

    const handleBrowseLocalDir = async () => {
        try {
            // Seed the chooser at the current local dir when it exists, or the
            // nearest existing ancestor: an imported/stale path must never reach
            // the native dialog (Fix G).
            const selected = await pickFile({ directory: true, multiple: false, defaultPath: await safePickerStartDir(quickConnectDirs.localDir), title: t('browser.local') });
            if (selected && typeof selected === 'string') {
                onQuickConnectDirsChange({ ...quickConnectDirs, localDir: selected });
            }
        } catch (e) {
            console.error('Folder picker error:', e);
        }
    };

    // Browse for SSH key file (SFTP)
    const handleBrowseSshKey = async () => {
        try {
            const selected = await pickFile({
                multiple: false,
                title: t('connection.selectSshKey'),
                filters: [
                    { name: t('connection.allFiles'), extensions: ['*'] },
                    { name: t('connection.sshKeys'), extensions: ['pem', 'key', 'ppk'] },
                ]
            });
            if (selected && typeof selected === 'string') {
                draft?.choose({ options: { private_key_path: selected } });
                onConnectionParamsChange({
                    ...connectionParams,
                    options: { ...connectionParams.options, private_key_path: selected }
                });
            }
        } catch (e) {
            console.error('File picker error:', e);
        }
    };

    const handleProtocolChange = (newProtocol: ProviderType, providerId?: string) => {
        // A reveal toggle must never carry over to another protocol's fields.
        setShowPassword(false);
        setShowFilenApiKey(false);
        // When editing a saved connection and switching between compatible protocols (FTP/FTPS/SFTP/SCP),
        // keep edit mode and only update protocol + port.
        if (editingProfileId
            && SWITCHABLE_PROTOCOLS.includes(newProtocol)
            && SWITCHABLE_PROTOCOLS.includes(protocol as ProviderType)
        ) {
            // SFTP and SCP are the same SSH server: the port, the key, the
            // timeout and an SFTP-only choice carry over.
            const sameSshServer = isSshProtocol(newProtocol) && isSshProtocol(protocol);
            // A preset of another protocol (SourceForge is SFTP) goes with the
            // switch, or the saved profile reopens as the preset's protocol.
            const presetId = selectedProviderId || connectionParams.providerId;
            const presetFits = presetFitsProtocol(presetId ? getProviderById(presetId)?.protocol : undefined, newProtocol);
            if (!presetFits) setSelectedProviderId(null);
            onConnectionParamsChange({
                ...connectionParams,
                ...(presetFits ? {} : { providerId: undefined }),
                protocol: newProtocol,
                port: sameSshServer ? connectionParams.port || getDefaultPort(newProtocol) : getDefaultPort(newProtocol),
                options: sameSshServer ? optionsAcrossSshSwitch(connectionParams.options) : {},
            });
            return;
        }

        // Issue #215: when editing a saved profile and switching to a
        // different mode of the SAME provider group (e.g. Koofr WebDAV ->
        // Koofr Native API, FileLu API -> FileLu S3), keep edit mode and
        // update protocol/providerId/options so the form re-renders with
        // mode-specific fields. The user then chooses Save-as-new or
        // Convert in the footer (modeChanged === true).
        if (editingProfileId && protocol) {
            const oldProviderId = selectedProviderId || connectionParams.providerId || undefined;
            const oldGroup = findActiveModeGroup(oldProviderId, protocol);
            const newGroup = findActiveModeGroup(providerId, newProtocol);
            if (oldGroup && oldGroup === newGroup) {
                // Stash the credentials of the mode we are leaving, then look
                // up the target mode's stash so a return visit restores exactly
                // what was typed there (incl. options-level secrets), instead
                // of wiping the API key / 2FA secret (#215). On a first visit
                // there is no stash, so the original carry-over behaviour holds.
                const oldKey = modeStashKey(oldProviderId, protocol);
                modeCredentialSnapshotsRef.current[oldKey] = {
                    username: connectionParams.username,
                    password: connectionParams.password,
                    server: connectionParams.server,
                    port: connectionParams.port,
                    options: connectionParams.options ? { ...connectionParams.options } : undefined,
                };
                const newKey = modeStashKey(providerId, newProtocol);
                const restored = modeCredentialSnapshotsRef.current[newKey];
                // Dosya's workspace is the WebDAV URL segment and the S3/native bucket.
                const dosyaWorkspaceFound = oldGroup.id === 'dosya'
                    ? dosyaWorkspace(connectionParams.options)
                        || (protocol === 'webdav' ? dosyaWorkspaceFromWebdav(connectionParams, quickConnectDirs.remoteDir) : undefined)
                    : undefined;
                if (dosyaWorkspaceFound === null && !restored && (newProtocol === 'dosya' || newProtocol === 's3')) {
                    setGitHubAlert({
                        title: t('toast.missingFields'),
                        message: [
                            t('connection.convertToMode', { mode: newProtocol === 's3' ? 'S3' : t('provider.modes.nativeApi') }),
                            dosyaWebdavUrlForWorkspace(t('connection.forms.dosyaWorkspacePlaceholder')),
                        ].join(': '),
                        type: 'error',
                    });
                    return;
                }
                const dosyaWorkspaceToCarry = dosyaWorkspaceFound ?? undefined;
                // Issue #215 (Ehud, security): the S3 "Secret Access Key" field
                // is the shared `password` slot relabeled, and the API "password"
                // is the same slot. Carrying it across modes leaked the Filen/
                // MEGA/FileLu account password into the S3 Secret Access Key on
                // the FIRST visit to a tab (no stash yet). Only groups that
                // authenticate every mode with the SAME credentials may carry
                // creds over; groups with structurally different secrets must
                // start blank on a never-visited tab. A restored stash (return
                // visit) still wins, so the user's own typed keys come back.
                const switchCreds = resolveModeSwitchCredentials(newGroup, restored, {
                    username: connectionParams.username,
                    password: connectionParams.password,
                });
                // #389: the password now shown for the mode we switched to becomes
                // the baseline for the "was it explicitly cleared?" check on Save.
                editHydratedPasswordRef.current = switchCreds.password;
                if (providerId) {
                    const provider = getProviderById(providerId);
                    if (provider) {
                        setSelectedProviderId(providerId);
                        onConnectionParamsChange({
                            ...connectionParams,
                            protocol: newProtocol,
                            port: restored?.port ?? (provider.defaults?.port || getDefaultPort(newProtocol)),
                            providerId: provider.id,
                            // Adopt the target preset's canonical endpoint. The
                            // modes in a group share an account but have
                            // DIFFERENT hosts (OpenDrive API dev.opendrive.com
                            // vs WebDAV webdav.opendrive.com), so carrying over
                            // the old server connected WebDAV to the API host
                            // and returned 404. Prefer the preset default; fall
                            // back to the current server only when the preset
                            // has none. A restored stash already holds this
                            // mode's own host, so it wins.
                            // An S3 mode takes its endpoint from the preset, never
                            // from the host of the mode being left (MEGA native ->
                            // MEGA S4 kept `mega.nz` with no region or endpoint).
                            server: restored ? restored.server : (dosyaWebdavUrlForWorkspace(providerId === 'dosya-webdav' ? dosyaWorkspaceToCarry : undefined) || provider.defaults?.server || (newProtocol === 's3' ? '' : connectionParams.server) || ''),
                            username: switchCreds.username,
                            password: switchCreds.password,
                            options: restored ? (restored.options ?? {}) : {
                                pathStyle: provider.defaults?.pathStyle,
                                region: presetDefaultS3Region(provider.id),
                                endpoint: resolveS3Endpoint(provider.id, presetDefaultS3Region(provider.id)) ?? undefined,
                                anonymous: provider.defaults?.anonymous,
                                webdavScheme: provider.defaults?.webdavScheme,
                                verifyCert: provider.defaults?.verifyCert,
                                allowCleartextStorage: provider.defaults?.allowCleartextStorage,
                                ...(dosyaWorkspaceToCarry && oldGroup.id === 'dosya' && newProtocol === 's3' ? { bucket: dosyaWorkspaceToCarry } : {}),
                            },
                        });
                        return;
                    }
                }
                // Preset-less native mode (Koofr native, OpenDrive native,
                // Filen native): drop the providerId and switch protocol.
                setSelectedProviderId(null);
                onConnectionParamsChange({
                    ...connectionParams,
                    protocol: newProtocol,
                    providerId: undefined,
                    port: restored?.port ?? getDefaultPort(newProtocol),
                    // Reset to the protocol's canonical native host so a switch
                    // from a sibling preset (OpenDrive WebDAV at
                    // webdav.opendrive.com) does not carry a wrong host into the
                    // native API mode, which would hit the WebDAV frontend (#368).
                    // A restored stash already holds this mode's own host, so it
                    // wins; other protocols keep the current server as before.
                    server: restored
                        ? restored.server
                        : oldGroup.id === 'dosya' && newProtocol === 'dosya'
                            ? 'api.dosya.dev'
                            : newProtocol === 'opendrive'
                                ? 'dev.opendrive.com'
                                : connectionParams.server,
                    username: switchCreds.username,
                    password: switchCreds.password,
                    options: restored ? (restored.options ?? {}) : (oldGroup.id === 'dosya' && newProtocol === 'dosya' && dosyaWorkspaceToCarry ? withDosyaWorkspace({}, dosyaWorkspaceToCarry) : {}),
                });
                return;
            }
        }

        // Exit edit mode when changing to an incompatible protocol
        if (editingProfileId) {
            endEditSession();
            setConnectionName('');
            setSaveConnection(false);
        }

        // Reset provider selection when protocol changes
        setSelectedProviderId(null);
        setPresetUnlocked({});
        setAdvancedUnlocked(false);

        // If a providerId was passed (e.g. SourceForge), auto-apply the preset
        if (providerId) {
            const provider = getProviderById(providerId);
            if (provider) {
                setSelectedProviderId(providerId);
                onConnectionParamsChange({
                    server: provider.defaults?.server || '',
                    username: '',
                    password: '',
                    protocol: newProtocol,
                    port: provider.defaults?.port || getDefaultPort(newProtocol),
                    providerId: provider.id,
                    options: newProtocol === 'mega' ? normalizeMegaOptions() : {
                        ...presetConnectionOptions(provider.id),
                    },
                });
                onQuickConnectDirsChange({
                    remoteDir: provider.defaults?.basePath || '',
                    localDir: '',
                });
                return;
            }
        }

        const protocolDefaults = connectionProfileDefaults(newProtocol);

        // Reset ALL form fields (clear previous server's credentials)
        onConnectionParamsChange({
            server: protocolDefaults.server || '',
            username: protocolDefaults.username || '',
            password: '',
            protocol: newProtocol,
            port: protocolDefaults.port || getDefaultPort(newProtocol),
            providerId: protocolDefaults.providerId,
            options: protocolDefaults.options || {},
        });
        onQuickConnectDirsChange({ remoteDir: '', localDir: '' });
    };

    // Handle provider selection (for S3/WebDAV)
    const handleProviderSelect = (provider: ProviderConfig) => {
        setSelectedProviderId(provider.id);
        setPresetUnlocked({});
        setAdvancedUnlocked(false);

        // Preset default region, or the first region option of a template preset
        const effectiveRegion = presetDefaultS3Region(provider.id);

        // Resolve S3 endpoint: static defaults.endpoint OR computed from endpointTemplate + region
        const resolvedEndpoint = provider.defaults?.endpoint
            || resolveS3Endpoint(provider.id, effectiveRegion)
            || undefined;

        // Apply provider defaults
        const newParams: ConnectionParams = {
            ...connectionParams,
            protocol: provider.protocol as ProviderType,
            server: provider.defaults?.server || '',
            port: provider.defaults?.port || getDefaultPort(provider.protocol as ProviderType),
            providerId: provider.isGeneric ? undefined : provider.id,
            options: {
                ...connectionParams.options,
                ...presetConnectionOptions(provider.id),
                region: effectiveRegion,
                endpoint: resolvedEndpoint,
            },
        };
        onConnectionParamsChange(newParams);
        onQuickConnectDirsChange({ remoteDir: provider.defaults?.basePath || '', localDir: quickConnectDirs.localDir });
    };

    // Dynamic server placeholder based on protocol and provider
    const getServerPlaceholder = () => {
        if (selectedProvider) {
            const serverField = selectedProvider.fields?.find(f => f.key === 'server');
            if (serverField?.placeholder) return presetText(serverField.placeholder);
            if (selectedProvider.defaults?.server) return selectedProvider.defaults.server.replace('https://', '');
        }
        switch (protocol) {
            case 'webdav':
                return 'cloud.example.com';
            case 's3':
                return 's3.amazonaws.com';
            case 'azure':
                return 'myaccount.blob.core.windows.net';
            case 'github':
                return t('protocol.githubOwnerRepoPlaceholder');
            case 'gitlab':
                return 'gitlab.com/owner/repo';
            default:
                return t('connection.serverPlaceholder');
        }
    };

    // Dynamic username label based on protocol
    const getUsernameLabel = () => {
        if (protocol === 'peer') return t('aeroShare.dialog.aliasLabel');
        // An S3 preset may name its own credential (Telnyx: a profile label, never
        // the API key); only a preset without one reads the generic label.
        if (protocol === 's3') return s3PresetCredentialLabel(credentialProvider, 'username') ?? t('connection.accessKeyId');
        if (protocol === 'azure') return t('connection.azureAccountName');
        if (protocol === 'github') return t('github.ownerRepo');
        if (protocol === 'gitlab') return t('gitlab.projectPath');
        // A selected preset can relabel the shared username field (Koofr,
        // OpenDrive, pCloud, Yandex WebDAV all declare "Email"), so a provider's
        // WebDAV mode reads the same label as its dedicated native form instead
        // of the generic "Username" (#369 label consistency). Mirrors how the
        // placeholder already prefers the preset field below.
        const presetLabel = selectedProvider?.fields?.find((f) => f.key === 'username')?.label;
        if (presetLabel) return presetLabel;
        return t('connection.username');
    };

    const getUsernamePlaceholder = () => {
        // A selected preset's own field placeholder wins over the protocol
        // default: the Filen Desktop local WebDAV bridge declares "admin"
        // (issue #215), which the generic WebDAV/opendrive default below would
        // otherwise mask, hiding from the user that AeroFTP tries "admin".
        const usernameField = selectedProvider?.fields?.find((f) => f.key === 'username');
        if (usernameField?.placeholder) return presetText(usernameField.placeholder);
        if (protocol === 's3') return 'AKIAIOSFODNN7EXAMPLE';
        if (protocol === 'azure') return 'aeroftp2026';
        if (protocol === 'opendrive' || protocol === 'webdav') return 'email@example.com';
        if ((usernameField?.label || '').toLowerCase().includes('email')) return 'email@example.com';
        return t('connection.usernamePlaceholder');
    };

    const getSuggestedConnectionName = () => {
        // Prefer the provider's *brand* name over its internal id: the id is a
        // lowercase slug, so the placeholder used to read "tabdigital" /
        // "pcloud" / "googledrive" where the rest of the app writes
        // TAB.DIGITAL, pCloud and Google Drive (#347).
        const base = ((selectedProvider?.isGeneric && protocol)
            ? protocol
            : (selectedProvider?.name || selectedProviderId || protocol || 'connection')
        ).replace(/[_\-]+/g, ' ').trim();
        const taken = new Set(
            savedProfiles
                .filter((p) => p.id !== editingProfileId)
                .map((p) => (p.name || '').trim().toLowerCase())
                .filter(Boolean)
        );
        if (!taken.has(base.toLowerCase())) return base;
        for (let i = 2; i < 100; i += 1) {
            const candidate = `${base} ${i}`;
            if (!taken.has(candidate.toLowerCase())) return candidate;
        }
        return base;
    };

    // Dynamic server label based on protocol.
    // For URL-based protocols (WebDAV, S3, Azure) we use "Endpoint URL" with a
    // Link2 icon; for hostname-based protocols (FTP/SFTP/FTPS) the simple
    // "Server" label fits.
    const getServerLabel = (): React.ReactNode => {
        if (protocol === 'peer') return 'AeroFTP-ID';
        if (protocol === 's3') {
            return <span className="inline-flex items-center gap-1.5"><Link2 size={12} className="text-gray-400" />{t('protocol.s3Endpoint')}</span>;
        }
        if (protocol === 'azure') {
            return <span className="inline-flex items-center gap-1.5"><Link2 size={12} className="text-gray-400" />{t('connection.azureEndpoint')}</span>;
        }
        if (protocol === 'webdav') {
            return <span className="inline-flex items-center gap-1.5"><Link2 size={12} className="text-gray-400" />{t('connection.endpointUrl')}</span>;
        }
        return t('connection.server');
    };

    // Dynamic password label based on protocol
    const getPasswordLabel = () => {
        if (protocol === 's3') return s3PresetCredentialLabel(credentialProvider, 'password') ?? t('connection.secretAccessKey');
        if (protocol === 'azure') return t('connection.azureAccessKey');
        if (protocol === 'github') return t('github.personalAccessToken');
        if (protocol === 'gitlab') return t('gitlab.accessToken');
        // Same as getUsernameLabel: honour a preset's own password label so the
        // WebDAV mode matches the native form ("App Password" for Koofr/Yandex,
        // "Password" for OpenDrive/pCloud) instead of the generic "Password".
        const presetLabel = selectedProvider?.fields?.find((f) => f.key === 'password')?.label;
        if (presetLabel) return presetLabel;
        return t('connection.password');
    };

    // Username/Password label rows with contextual signup / password-gen links inline.
    // The links live next to the field they help with (more discoverable than a footer row).
    const renderUsernameLabel = (overrideText?: string) => (
        <div className="flex items-center justify-between gap-2 mb-1.5">
            <label className="block text-sm font-medium">{overrideText ?? getUsernameLabel()}</label>
            {/* Link and its copy button are one group: the row is
                justify-between, so as three loose children the space would be
                shared between all of them and the copy would drift to the far
                right, away from the link it belongs to. */}
            {accountSignupUrl && (
                <span className="inline-flex items-center shrink-0">
                    <a
                        href={`${accountSignupUrl}${accountSignupUrl.includes('?') ? '&' : '?'}utm_source=aeroftp`}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="inline-flex items-center gap-1 text-xs text-emerald-500 hover:text-emerald-600 dark:text-emerald-400 dark:hover:text-emerald-300"
                    >
                        <ExternalLink size={10} />
                        {t('connection.createAccount')}
                    </a>
                    <CopyLinkButton url={`${accountSignupUrl}${accountSignupUrl.includes('?') ? '&' : '?'}utm_source=aeroftp`} />
                </span>
            )}
        </div>
    );

    const renderPasswordLabel = (overrideText?: string) => (
        <div className="flex items-center justify-between gap-2 mb-1.5">
            <label className="block text-sm font-medium">{overrideText ?? getPasswordLabel()}</label>
            {accountPasswordGenUrl && (
                <span className="inline-flex items-center shrink-0">
                    <a
                        href={accountPasswordGenUrl}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="inline-flex items-center gap-1 text-xs text-amber-500 hover:text-amber-600 dark:text-amber-400 dark:hover:text-amber-300"
                    >
                        <KeyRound size={10} />
                        {t('connection.generatePassword')}
                    </a>
                    <CopyLinkButton url={accountPasswordGenUrl} />
                </span>
            )}
        </div>
    );

    // #369: the 2FA code fields (Filen / MEGA / Internxt) accept digits only,
    // so a stray letter or space can never make a TOTP silently wrong. Shared
    // by all three forms so the behaviour stays identical. The 6-digit clamp
    // lives HERE, not in a maxLength attribute: the DOM truncates a paste
    // BEFORE the change event, so "123 456" under maxLength arrived as
    // "123 45" and stripped to five digits, silently corrupting the code.
    const handleTotpCodeChange = (raw: string) => {
        const digits = raw.replace(/\D/g, '').slice(0, 6);
        onConnectionParamsChange({
            ...connectionParams,
            options: { ...connectionParams.options, two_factor_code: digits || undefined },
        });
    };

    const parseEndpointPort = (value: string, fallback: number) => {
        try {
            const url = new URL(value);
            if (url.port) return parseInt(url.port, 10) || fallback;
            return url.protocol === 'http:' ? 80 : url.protocol === 'https:' ? 443 : fallback;
        } catch {
            return fallback;
        }
    };

    // Issue #215: ask the backend to run `mega-webdav /` and fill the Endpoint
    // URL from its output, mirroring the mega-df quota probe. Requires an active
    // MEGAcmd login; the typed error from the backend is surfaced inline.
    const handleFetchMegaWebdavUrl = async () => {
        setMegaWebdavError(null);
        setMegaWebdavFetching(true);
        try {
            const url = await invoke<string>('mega_webdav_url');
            if (url) {
                onConnectionParamsChange({
                    ...connectionParams,
                    server: url,
                    username: '',
                    password: '',
                    port: parseEndpointPort(url, connectionParams.port || 4443),
                    options: { ...(connectionParams.options || {}), anonymous: true },
                });
            }
        } catch (e) {
            setMegaWebdavError(typeof e === 'string' ? e : String(e));
        } finally {
            setMegaWebdavFetching(false);
        }
    };

    // Provider logo for connect buttons (OAuth/API providers show their logo instead of Cloud icon)
    const ConnectIcon = (() => {
        const logoId = selectedProviderId || protocol || '';
        const Logo = PROVIDER_LOGOS[logoId];
        if (Logo) return <Logo size={18} />;
        return <Cloud size={18} />;
    })();

    /**
     * Issue #215: shared footer rendered whenever the operator switched
     * to a different mode of the SAME provider group while editing a
     * saved profile. Three explicit choices: Cancel, Save-as-new (the
     * original is preserved), Convert (the original is replaced in slot
     * with a 10s Undo toast).
     */
    const renderModeChangedFooter = () => {
        const convertMissingPassword = modeConvertNeedsPassword(protocol, activeProviderId, connectionParams.password, connectionParams.options?.private_key_path);
        return (
        <>
            <div className="flex flex-wrap gap-2 pt-2">
                <button
                    onClick={handleCancelEditAndClose}
                    className="px-4 py-3 bg-gray-200 dark:bg-gray-700 text-gray-700 dark:text-gray-300 font-medium rounded-lg hover:bg-gray-300 dark:hover:bg-gray-600 transition-colors"
                    title={t('connection.cancelEditing')}
                >
                    <X size={20} />
                </button>
                <button
                    onClick={() => whileSaving(handleSaveAsNew)}
                    disabled={loading || remotePathEscapesOverlay || overlaySaveBlocked}
                    className="flex-1 min-w-[140px] py-3 px-4 rounded-lg font-medium text-white bg-green-600 hover:bg-green-700 transition-colors flex items-center justify-center gap-2 disabled:opacity-50 disabled:cursor-not-allowed"
                    title={t('connection.saveAsNewProfileTitle')}
                >
                    <Copy size={18} />
                    <span className="truncate">{t('connection.saveAsNewProfile')}</span>
                </button>
                <button
                    onClick={() => whileSaving(handleConvertMode)}
                    disabled={loading || remotePathEscapesOverlay || overlaySaveBlocked || convertMissingPassword}
                    className="flex-1 min-w-[140px] py-3 px-4 rounded-lg font-medium text-white bg-orange-600 hover:bg-orange-700 transition-colors flex items-center justify-center gap-2 disabled:opacity-50 disabled:cursor-not-allowed"
                    title={t('connection.convertReplacesOriginal')}
                >
                    <ArrowRightLeft size={18} />
                    <span className="truncate">{t('connection.convertToMode', { mode: targetModeLabel })}</span>
                </button>
            </div>
            <p className="text-[11px] text-orange-700 dark:text-orange-300 text-center pt-1 leading-snug">
                {t('connection.convertReplacesOriginal')}
            </p>
        </>
        );
    };

    /**
     * Renders the right column (paths + save + button) for the 2-column layout.
     * Also used inline for single-column providers.
     * This replaces 9+ duplicated blocks across protocol branches.
     */
    const renderRightColumn = (opts: {
        disabled: boolean;
        buttonColorClass: string;
        buttonText?: React.ReactNode;
        remotePathPlaceholder?: string;
        connectionNameKey?: string;
        showE2ENote?: string;
        showIconPicker?: boolean;
        showCancelSaveAsNew?: boolean;
        hideSaveButton?: boolean;
        // When set, the footer button persists metadata via this handler instead of
        // connecting (used to save a name / local-path edit on an OAuth profile
        // without re-running the sign-in). The button honours the `disabled` opt so
        // callers can gate it on a dirty check.
        saveOverride?: () => void | Promise<void>;
        // Paired Cancel next to a `saveOverride` Save, so the footer is not a lone
        // Save button (closes the form tab / exits edit mode).
        cancelOverride?: () => void;
    }) => {
        const {
            disabled: btnDisabled,
            buttonColorClass,
            buttonText,
            remotePathPlaceholder = t('connection.initialRemotePath'),
            connectionNameKey = getSuggestedConnectionName(),
            showE2ENote,
            showIconPicker: showIcon = true,
            showCancelSaveAsNew = false,
            hideSaveButton = false,
            saveOverride,
            cancelOverride,
        } = opts;
        const isSourceForge = selectedProviderId === 'sourceforge';
        const sfPrefix = '/home/frs/project/';
        return (
            <div className="space-y-3">
                {/* #215 (Ehud redesign): profile name + inline icon block, moved to
                    the top of the column. The icon sits Google-Docs style,
                    immediately to the left of the name input. */}
                <div className="pb-3 border-b border-gray-200 dark:border-gray-700/50">
                    <label className="block text-sm font-medium mb-1.5 flex items-center gap-1.5">
                        <Save size={14} />
                        {t('connection.profileName')}
                    </label>
                    <div className="flex items-center gap-2">
                        {showIcon && renderProfileIconButton()}
                        <input
                            type="text"
                            value={connectionName}
                            onChange={(e) => setConnectionName(e.target.value)}
                            placeholder={connectionNameKey}
                            className="flex-1 px-4 py-2.5 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-blue-500 focus:border-transparent"
                        />
                        {showIcon && customIconForSave && (
                            <button
                                type="button"
                                onClick={() => setCustomIconForSave(undefined)}
                                title={t('settings.removeIcon')}
                                className="p-1.5 shrink-0 rounded-lg hover:bg-red-100 dark:hover:bg-red-900/30 text-red-500 transition-colors"
                            >
                                <X size={14} />
                            </button>
                        )}
                    </div>
                </div>
                {/* Local Path first: a local folder is set in almost every case, so
                    it is the more important field. Remote Path follows (#215). */}
                <div>
                    <label className="block text-sm font-medium mb-1.5">{t('browser.local')} {t('browser.path')}</label>
                    <div className="flex gap-2">
                        <input
                            type="text"
                            value={quickConnectDirs.localDir}
                            onChange={(e) => onQuickConnectDirsChange({ ...quickConnectDirs, localDir: e.target.value })}
                            className="flex-1 px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                            placeholder={t('connection.initialLocalPath')}
                        />
                        <button
                            type="button"
                            onClick={handleBrowseLocalDir}
                            className="px-3 py-2.5 bg-gray-200 dark:bg-gray-600 hover:bg-gray-300 dark:hover:bg-gray-500 rounded-lg transition-colors"
                            title={t('common.browse')}
                        >
                            <FolderOpen size={16} />
                        </button>
                    </div>
                </div>
                {/* Remote Path: optional for most providers (writable root), so it sits
                    below Local Path. Hidden for an AeroShare friend (a read-only replica
                    has no remote-path concept). SourceForge: prefix + project name. */}
                {!isPeer && (
                <div>
                    <label className="block text-sm font-medium mb-1.5">
                        {isSourceForge ? t('protocol.sourceforgeProject') : `${t('browser.remote')} ${t('browser.path')}`}
                    </label>
                    {isSourceForge ? (
                        <div className="flex items-center gap-0">
                            <span className="px-3 py-2.5 bg-gray-100 dark:bg-gray-600 border border-r-0 border-gray-300 dark:border-gray-600 rounded-l-lg text-sm text-gray-500 dark:text-gray-400 whitespace-nowrap select-none">
                                {sfPrefix}
                            </span>
                            <input
                                type="text"
                                value={quickConnectDirs.remoteDir.replace(sfPrefix, '')}
                                onChange={(e) => {
                                    const project = e.target.value.replace(/^\/+/, '');
                                    onQuickConnectDirsChange({ ...quickConnectDirs, remoteDir: sfPrefix + project });
                                }}
                                className="flex-1 px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-r-lg text-sm"
                                placeholder="aeroftp"
                            />
                        </div>
                    ) : (
                        <input
                            type="text"
                            value={quickConnectDirs.remoteDir}
                            onChange={(e) => onQuickConnectDirsChange({ ...quickConnectDirs, remoteDir: e.target.value })}
                            className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm disabled:opacity-60 disabled:cursor-not-allowed"
                            placeholder={remotePathPlaceholder}
                        />
                    )}
                    {remotePathEscapesOverlay && (
                        <p className="text-xs text-red-600 dark:text-red-400 mt-1">
                            {t('aerocryptProfile.remotePathMustReachOverlay', { path: pinnedOverlayAnchor })}
                        </p>
                    )}
                </div>
                )}
                {/* OpenDrive (#252): default privacy applied to newly created
                    folders and uploaded files. Only on the OpenDrive native API
                    form (absent on WebDAV -> WebDAV uses OpenDrive's defaults). */}
                {protocol === 'opendrive' && (
                    <div>
                        <label className="block text-sm font-medium mb-1.5">
                            {t('connection.opendriveDefaultPrivacy')}
                        </label>
                        <select
                            value={connectionParams.options?.opendriveDefaultPrivacy || 'private'}
                            onChange={(e) => onConnectionParamsChange({
                                ...connectionParams,
                                options: {
                                    ...connectionParams.options,
                                    opendriveDefaultPrivacy: e.target.value as 'private' | 'public' | 'hidden',
                                },
                            })}
                            className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-cyan-500 focus:border-cyan-500"
                        >
                            <option value="private">{t('properties.privacyPrivate')}</option>
                            <option value="public">{t('properties.privacyPublic')}</option>
                            <option value="hidden">{t('properties.privacyHidden')}</option>
                        </select>
                        <p className="text-xs text-gray-400 mt-1.5">{t('connection.opendriveDefaultPrivacyHelp')}</p>
                    </div>
                )}
                {/* Profile name + icon block relocated to the top of this column
                    (see the #215 redesign block above). */}
                {/* P3: AeroCrypt Profile. Bind an encrypted overlay to this
                    profile so the standard dual-panel renders transparently
                    decrypted (Filen/MEGA-style). Remote/local scope come from the
                    paths above. Offered on every provider-API backend. */}
                {overlayEligible && (
                    <div className="rounded-lg border border-gray-300 dark:border-gray-600 overflow-hidden">
                        {/* Ehud #276 (17324431): collapsible "Wrappers / Overlays" parent so
                            the Quick Connect page stays uncluttered. Crypt is the first
                            sub-section; future overlays slot in alongside it. */}
                        <button
                            type="button"
                            onClick={() => setOverlaysExpanded((v) => !v)}
                            className="w-full flex items-center gap-2 px-3 py-2.5 text-sm font-medium text-gray-700 dark:text-gray-200 hover:bg-gray-50 dark:hover:bg-gray-700/40"
                        >
                            <Shield size={15} className="text-emerald-600 dark:text-emerald-400" />
                            {t('aerocryptProfile.overlaysSection')}
                            {aeroCryptEnabled && (
                                <span className="text-[10px] uppercase tracking-wide px-1.5 py-0.5 rounded bg-emerald-500/15 text-emerald-700 dark:text-emerald-300">{t('aerocryptProfile.overlaysActiveBadge')}</span>
                            )}
                            <ChevronDown size={14} className={`ml-auto transition-transform duration-200 ${overlaysExpanded ? 'rotate-180' : ''}`} />
                        </button>
                        {overlaysExpanded && (
                        <div className="p-3 border-t border-gray-200 dark:border-gray-700">
                        {/* #369: Overlays Remote Path field (one for all overlays).
                            Placed outside the emerald box per design. Empty value means
                            "same as Remote Path" (no schema change; re-uses remoteScope). */}
                        <div className="mb-3">
                            <label className="block text-xs font-medium text-gray-600 dark:text-gray-400 mb-1">
                                {t('aerocryptProfile.overlaysRemotePath')}
                            </label>
                            <input
                                type="text"
                                value={overlaysRemotePath}
                                disabled={overlayFieldsLocked}
                                onChange={(e) => {
                                    const v = e.target.value;
                                    setOverlaysRemotePath(v);
                                    const valid = isValidOverlayScope(resolveOverlayScope(v, quickConnectDirs.remoteDir, protocol), quickConnectDirs.remoteDir, protocol);
                                    setOverlaysRemotePathError(valid ? null : t('aerocryptProfile.overlaysRemotePathInvalid'));
                                }}
                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm disabled:opacity-60 disabled:cursor-not-allowed"
                                placeholder="/"
                            />
                            <p className="mt-1 text-xs text-gray-400 dark:text-gray-500">
                                {t('aerocryptProfile.overlaysRemotePathHint')}
                            </p>
                            {/* #369 F5: the scope is the encryption anchor, immutable once the
                                overlay is bound (like the Remote Path and the other crypt fields);
                                editing it on an existing vault would orphan the encrypted data. */}
                            {overlayFieldsLocked && (
                                <p className="mt-1 text-xs text-amber-600 dark:text-amber-400">{t('aerocryptProfile.overlaysPathLockedNote')}</p>
                            )}
                            {overlaysRemotePathError && (
                                <p className="mt-1 text-xs text-red-600 dark:text-red-400">{overlaysRemotePathError}</p>
                            )}

                        </div>
                        <div className="rounded-lg border border-emerald-300/60 dark:border-emerald-700/50 bg-emerald-50/50 dark:bg-emerald-900/20 p-3 space-y-2">
                        <Checkbox
                            checked={aeroCryptEnabled}
                            onChange={setAeroCryptEnabled}
                            label={t('aerocryptProfile.enable')}
                            labelClassName="text-sm font-medium"
                        />
                        <p className="text-xs text-gray-500 dark:text-gray-400">{t('aerocryptProfile.hint')}</p>
                        {aeroCryptEnabled && (
                            <div className="space-y-2 pt-1">
                                {/* Ehud #276 (17324431): Rclone Crypt on the left, it is the
                                    older format. AeroCrypt native sits to its right. */}
                                <div className="flex gap-2">
                                    <button
                                        type="button"
                                        disabled={overlayFieldsLocked}
                                        onClick={() => setAeroCryptKind('rclone-crypt')}
                                        className={`flex-1 px-3 py-2 rounded-lg text-xs border transition-colors ${aeroCryptKind === 'rclone-crypt' ? 'border-emerald-500 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300' : 'border-gray-300 dark:border-gray-600 text-gray-600 dark:text-gray-400'} ${overlayFieldsLocked ? 'opacity-60 cursor-not-allowed' : ''}`}
                                    >
                                        {t('aerocryptProfile.kindRclone')}
                                    </button>
                                    <button
                                        type="button"
                                        disabled={overlayFieldsLocked}
                                        onClick={() => setAeroCryptKind('aerocrypt')}
                                        className={`flex-1 px-3 py-2 rounded-lg text-xs border transition-colors ${aeroCryptKind === 'aerocrypt' ? 'border-emerald-500 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300' : 'border-gray-300 dark:border-gray-600 text-gray-600 dark:text-gray-400'} ${overlayFieldsLocked ? 'opacity-60 cursor-not-allowed' : ''}`}
                                    >
                                        {t('aerocryptProfile.kindNative')}
                                    </button>
                                </div>
                                {!aeroCryptKind && (
                                    <p className="text-xs text-amber-600 dark:text-amber-400">{t('aerocryptProfile.chooseKind')}</p>
                                )}
                                {aeroCryptKind && (<>
                                {/* Ehud #276 (17324431): per-kind interop note. The native
                                    format is AeroFTP-only; rclone-crypt is the standard rclone
                                    format and stays decryptable by rclone itself. */}
                                <p className="text-xs text-gray-500 dark:text-gray-400">
                                    {aeroCryptKind === 'rclone-crypt' ? t('aerocryptProfile.hintRclone') : t('aerocryptProfile.hintNative')}
                                </p>
                                <div>
                                    <label className="block text-xs font-medium text-gray-600 dark:text-gray-400 mb-1">{t('aerocryptProfile.passwordLabel')}</label>
                                    <div className="relative">
                                        {/* Ehud #215: on a bound overlay the field is locked,
                                            and the eye reads the stored password back from the
                                            vault so it can be seen and copied, as with the Filen
                                            API key. Read-only rather than disabled while shown,
                                            since a disabled field cannot be selected. */}
                                        <input
                                            type={showAeroCryptPassword ? 'text' : 'password'}
                                            data-clipboard-secret="true"
                                            value={overlayFieldsLocked ? (showAeroCryptPassword ? (revealedCrypt.pw ?? '') : '') : aeroCryptPassword}
                                            disabled={overlayFieldsLocked && !(showAeroCryptPassword && revealedCrypt.pw)}
                                            readOnly={overlayFieldsLocked}
                                            onChange={(e) => {
                                                setAeroCryptPassword(e.target.value);
                                                // A value typed now has a form: as typed, until said otherwise.
                                                if (aeroCryptPasswordForm === undefined) setAeroCryptPasswordForm('clear');
                                            }}
                                            placeholder={editingProfileId && !aeroCryptPassword ? t('aerocryptProfile.passwordStored') : t('aerocryptProfile.passwordPlaceholder')}
                                            className="w-full px-4 py-2.5 pr-20 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm disabled:opacity-60 disabled:cursor-not-allowed"
                                        />
                                        {!overlayFieldsLocked && (
                                            <InlinePasswordGenerator
                                                onGenerated={(value) => {
                                                    setAeroCryptPassword(value);
                                                    setAeroCryptConfirm(value);
                                                    // Generated here, so as typed: never an rclone.conf value.
                                                    setAeroCryptPasswordForm('clear');
                                                }}
                                                className="absolute right-9 top-1/2 -translate-y-1/2"
                                            />
                                        )}
                                        {overlayFieldsLocked && showAeroCryptPassword && !!revealedCrypt.pw && (
                                            <CopySecretButton
                                                value={revealedCrypt.pw}
                                                className="absolute right-9 top-1/2 -translate-y-1/2"
                                            />
                                        )}
                                        <button data-agent="deny"
                                            type="button"
                                            tabIndex={-1}
                                            onClick={() => {
                                                if (!showAeroCryptPassword) void revealStoredCryptSecret('pw');
                                                setShowAeroCryptPassword((v) => !v);
                                            }}
                                            className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-200"
                                        >
                                            {showAeroCryptPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                        </button>
                                    </div>
                                </div>
                                {aeroCryptKind === 'rclone-crypt' && (
                                    <CryptSecretFormChoice
                                        legend={t('aerocryptProfile.passwordLabel')}
                                        value={aeroCryptPasswordForm}
                                        confirmChange={overlayFieldsLocked}
                                        missing={cryptFormsHalfRecorded}
                                        onChange={(form) => {
                                            setAeroCryptPasswordForm(form);
                                            // What the eye showed was read in the old form.
                                            setRevealedCrypt((prev) => ({ ...prev, pw: undefined }));
                                            setShowAeroCryptPassword(false);
                                        }}
                                    />
                                )}
                                {/* #322: strength meter + a set-once confirm with live match.
                                    The overlay credentials are immutable once data exists, so a
                                    confirm guards against a typo that would lock the blobs forever.
                                    Both hidden when editing a locked binding. */}
                                {!overlayFieldsLocked && aeroCryptPassword.length > 0 && (
                                    <PasswordStrengthBar password={aeroCryptPassword} />
                                )}
                                {!overlayFieldsLocked && (
                                    <div>
                                        <label className="block text-xs font-medium text-gray-600 dark:text-gray-400 mb-1">{t('password.confirm')}</label>
                                        <div className="relative">
                                            <input
                                                type={showAeroCryptPassword ? 'text' : 'password'}
                                                data-clipboard-secret="true"
                                                value={aeroCryptConfirm}
                                                onChange={(e) => setAeroCryptConfirm(e.target.value)}
                                                placeholder={t('password.confirmPlaceholder')}
                                                className="w-full px-4 py-2.5 pr-10 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                            />
                                            <button data-agent="deny"
                                                type="button"
                                                tabIndex={-1}
                                                onClick={() => setShowAeroCryptPassword((v) => !v)}
                                                className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-200"
                                            >
                                                {showAeroCryptPassword ? <EyeOff size={16} /> : <Eye size={16} />}
                                            </button>
                                        </div>
                                        <PasswordMatchHint password={aeroCryptPassword} confirm={aeroCryptConfirm} />
                                    </div>
                                )}
                                {aeroCryptKind === 'aerocrypt' && (
                                    <>
                                        {/* Ehud #347 (18352480): default salt leads, the header
                                            toggle follows it, and the keyfile moves into a
                                            disclosure below. The two portability toggles are one
                                            decision and now sit together instead of straddling
                                            the keyfile, which is a different axis (second
                                            factor).

                                            What this deliberately does NOT do is hide the header
                                            toggle and the keyfile once default salt is on. The
                                            wish assumed a default-salt vault needs nothing else
                                            to be reopened, but no unlock path reconstructs a
                                            config from the public salt: apply_overlay in
                                            crypt_overlay_provider.rs opens a vault from the
                                            remote marker or from the local keystore, and the
                                            only third branch is bootstrap-a-new-vault. Hiding
                                            the header would steer default-salt users away from
                                            the one copy of their config that travels with the
                                            data. A keyfile is likewise legal alongside default
                                            salt, and is in fact the answer to the linkability
                                            the toggle's own hint warns about.

                                            D1-D3: opt-in default-salt (public constant) for
                                            headerless password-only portability. Gated by
                                            password entropy alone: the attestation checkbox and
                                            the 128/256 tier radios were removed (#369), because
                                            neither reached the backend. */}
                                        <div className="flex flex-col gap-1.5 mt-2 mb-4">
                                            <label className="flex items-start gap-3 cursor-pointer group">
                                                <div className="relative flex items-center h-5 mt-0.5">
                                                    <input
                                                        type="checkbox"
                                                        checked={aeroCryptDefaultSalt}
                                                        onChange={(e) => setAeroCryptDefaultSalt(e.target.checked)}
                                                        disabled={overlayFieldsLocked || !canToggleDefaultSalt}
                                                        className="peer sr-only"
                                                    />
                                                    <div className="w-9 h-5 bg-gray-200 dark:bg-gray-700 peer-focus:outline-none peer-focus:ring-2 peer-focus:ring-emerald-500/30 rounded-full peer peer-checked:after:translate-x-full peer-checked:after:border-white after:content-[''] after:absolute after:top-[2px] after:left-[2px] after:bg-white after:border-gray-300 after:border after:rounded-full after:h-4 after:w-4 after:transition-all peer-checked:bg-emerald-500 disabled:opacity-50 transition-colors"></div>
                                                </div>
                                                <div className="flex flex-col text-sm">
                                                    <span className={`font-medium transition-colors ${overlayFieldsLocked || !canToggleDefaultSalt ? 'text-gray-400 dark:text-gray-500' : 'text-gray-700 dark:text-gray-300 group-hover:text-gray-900 dark:group-hover:text-gray-100'}`}>
                                                        {t('aerocryptProfile.defaultSaltToggle')}
                                                    </span>
                                                    <span className={`text-xs mt-0.5 leading-relaxed ${overlayFieldsLocked || !canToggleDefaultSalt ? 'text-gray-400/80 dark:text-gray-500/80' : 'text-gray-500 dark:text-gray-400'}`}>
                                                        {t('aerocryptProfile.defaultSaltToggleHint')}
                                                    </span>
                                                </div>
                                            </label>

                                            {/* #9 (Ehud): the toggle is entropy-gated (strengthLevel 4 + length),
                                                so without feedback it reads as "broken". Say why, with a live
                                                counter, when it is disabled by the password (not by a locked binding). */}
                                            {!overlayFieldsLocked && !canToggleDefaultSalt && (
                                                <span className="ml-12 text-xs text-amber-600 dark:text-amber-400 leading-relaxed">
                                                    {t('aerocryptProfile.defaultSaltNeedsStronger')} ({pwLen}/{requiredLen})
                                                </span>
                                            )}

                                            {/* Ehud #369: print the one public salt so it can be read,
                                                copied and backed up. */}
                                            <DefaultSaltDisclosure className="ml-12 mt-1.5 text-xs" />

                                            {/* The toggle stays on while the password no longer clears the
                                                floor: say so and block the save, rather than saving a
                                                per-vault salt behind an on-looking toggle (#276). */}
                                            {defaultSaltEntropyMismatch && (
                                                <span className="ml-12 text-xs text-red-600 dark:text-red-400 leading-relaxed">
                                                    {t('aerocryptProfile.defaultSaltNeedsStronger')} ({pwLen}/{requiredLen})
                                                </span>
                                            )}
                                        </div>

                                        <div className="flex flex-col gap-1.5 mt-2 mb-4">
                                            <label className="flex items-start gap-3 cursor-pointer group">
                                                <div className="relative flex items-center h-5 mt-0.5">
                                                    <input
                                                        type="checkbox"
                                                        checked={aeroCryptWithHeader}
                                                        onChange={(e) => setAeroCryptWithHeader(e.target.checked)}
                                                        disabled={overlayFieldsLocked}
                                                        className="peer sr-only"
                                                    />
                                                    <div className="w-9 h-5 bg-gray-200 dark:bg-gray-700 peer-focus:outline-none peer-focus:ring-2 peer-focus:ring-emerald-500/30 rounded-full peer peer-checked:after:translate-x-full peer-checked:after:border-white after:content-[''] after:absolute after:top-[2px] after:left-[2px] after:bg-white after:border-gray-300 after:border after:rounded-full after:h-4 after:w-4 after:transition-all peer-checked:bg-emerald-500 disabled:opacity-50 transition-colors"></div>
                                                </div>
                                                <div className="flex flex-col text-sm">
                                                    <span className={`font-medium transition-colors ${overlayFieldsLocked ? 'text-gray-400 dark:text-gray-500' : 'text-gray-700 dark:text-gray-300 group-hover:text-gray-900 dark:group-hover:text-gray-100'}`}>
                                                        {t('aerocryptProfile.headerToggle')}
                                                    </span>
                                                    <span className={`text-xs mt-0.5 leading-relaxed ${overlayFieldsLocked ? 'text-gray-400/80 dark:text-gray-500/80' : 'text-gray-500 dark:text-gray-400'}`}>
                                                        {t('aerocryptProfile.headerToggleHint')}
                                                    </span>
                                                </div>
                                            </label>
                                        </div>

                                        {/* AeroCrypt Tier 1 keyfile (optional second factor). The PATH
                                            stays editable even when the binding is locked: set-once
                                            applies to the FACTOR, not to where the file lives (re-point
                                            after import needs this). A mismatch fails closed at unlock.

                                            Ehud #347 (18352480): collapsed by default so the common
                                            password-only setup is three controls instead of six, but
                                            the summary always states which of the two it is, and it
                                            starts open whenever a keyfile is actually set. Nothing that
                                            is configured is ever behind a closed disclosure. */}
                                        <details open={!!aeroCryptKeyfilePath} className="mb-1">
                                            <summary className="cursor-pointer select-none text-xs font-medium text-gray-600 dark:text-gray-400">
                                                {t('aerocryptProfile.keyfileLabel')}
                                                <span className="ml-1 font-normal text-gray-500 dark:text-gray-500">
                                                    ({aeroCryptKeyfilePath ? aeroCryptKeyfilePath.split(/[\\/]/).pop() : t('aerocryptProfile.keyfilePlaceholder')})
                                                </span>
                                            </summary>
                                            <div className="mt-1.5">
                                            <div className="flex gap-2">
                                                <input
                                                    type="text"
                                                    value={aeroCryptKeyfilePath}
                                                    readOnly
                                                    placeholder={t('aerocryptProfile.keyfilePlaceholder')}
                                                    className="flex-1 min-w-0 px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm truncate"
                                                    title={aeroCryptKeyfilePath || undefined}
                                                    aria-label={t('aerocryptProfile.keyfileLabel')}
                                                />
                                                <button
                                                    type="button"
                                                    onClick={handleChooseKeyfile}
                                                    className="shrink-0 whitespace-nowrap px-3 py-2 rounded-lg text-xs font-medium border border-gray-300 dark:border-gray-600 text-gray-600 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700"
                                                >
                                                    {t('aerocryptProfile.keyfileChoose')}
                                                </button>
                                                <button
                                                    type="button"
                                                    onClick={handleGenerateKeyfile}
                                                    title={t('aerocryptProfile.keyfileStorageHint')}
                                                    className="shrink-0 whitespace-nowrap px-3 py-2 rounded-lg text-xs font-medium border border-emerald-400/60 text-emerald-700 dark:text-emerald-300 hover:bg-emerald-500/10"
                                                >
                                                    {t('aerocryptProfile.keyfileGenerate')}
                                                </button>
                                            </div>
                                            {keyfileError && (
                                                <p className="mt-1 text-xs text-red-600 dark:text-red-400 break-words">{keyfileError}</p>
                                            )}
                                            {keyfileJustGenerated && (
                                                <p className="mt-1 text-xs text-amber-600 dark:text-amber-400">{t('aerocryptProfile.keyfileGeneratedBackup')}</p>
                                            )}
                                            <p className="mt-1 text-xs text-gray-500 dark:text-gray-400">
                                                {overlayFieldsLocked ? t('aerocryptProfile.keyfileRepointHint') : t('aerocryptProfile.keyfileHint')}
                                            </p>
                                            </div>
                                        </details>
                                    </>
                                )}
                                {/* rclone-crypt interop (P3.3b): salt + filename/dir-name
                                    encryption so the bound profile auto-unlocks like native.
                                    Native AeroCrypt reads these from its marker. */}
                                {aeroCryptKind === 'rclone-crypt' && (
                                    <>
                                        <div>
                                            {/* Ehud #347 (18352443): rclone calls this field
                                                password2, and someone pasting it out of
                                                rclone.conf needs that name to find it. The
                                                unlock dialog already said so; this label was a
                                                second copy of the same string that never got
                                                the rename. One key now, so it cannot drift
                                                again, and it is the one the placeholder below
                                                already reads from. */}
                                            <label className="block text-xs font-medium text-gray-600 dark:text-gray-400 mb-1">{t('aerocrypt.salt')}</label>
                                            <div className="relative">
                                                <input
                                                    type={showAeroCryptSalt ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={overlayFieldsLocked ? (showAeroCryptSalt ? (revealedCrypt.salt ?? '') : '') : aeroCryptSalt}
                                                    disabled={overlayFieldsLocked && !(showAeroCryptSalt && revealedCrypt.salt)}
                                                    readOnly={overlayFieldsLocked}
                                                    onChange={(e) => {
                                                        setAeroCryptSalt(e.target.value);
                                                        if (aeroCryptSaltForm === undefined) setAeroCryptSaltForm('clear');
                                                    }}
                                                    placeholder={editingProfileId && !aeroCryptSalt ? t('aerocryptProfile.passwordStored') : t('aerocrypt.saltPlaceholder')}
                                                    className="w-full px-4 py-2.5 pr-20 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm disabled:opacity-60 disabled:cursor-not-allowed"
                                                />
                                                {overlayFieldsLocked && showAeroCryptSalt && !!revealedCrypt.salt && (
                                                    <CopySecretButton
                                                        value={revealedCrypt.salt}
                                                        className="absolute right-9 top-1/2 -translate-y-1/2"
                                                    />
                                                )}
                                                <button data-agent="deny"
                                                    type="button"
                                                    tabIndex={-1}
                                                    onClick={() => {
                                                        if (!showAeroCryptSalt) void revealStoredCryptSecret('salt');
                                                        setShowAeroCryptSalt((v) => !v);
                                                    }}
                                                    className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-200"
                                                >
                                                    {showAeroCryptSalt ? <EyeOff size={16} /> : <Eye size={16} />}
                                                </button>
                                            </div>
                                            <CryptSecretFormChoice
                                                legend={t('aerocrypt.salt')}
                                                value={aeroCryptSaltForm}
                                                confirmChange={overlayFieldsLocked}
                                                missing={cryptFormsHalfRecorded}
                                                onChange={(form) => {
                                                    setAeroCryptSaltForm(form);
                                                    // What the eye showed was read in the old form.
                                                    setRevealedCrypt((prev) => ({ ...prev, salt: undefined }));
                                                    setShowAeroCryptSalt(false);
                                                }}
                                            />
                                        </div>
                                        <select
                                            value={aeroCryptFilenameEnc}
                                            disabled={overlayFieldsLocked}
                                            onChange={(e) => setAeroCryptFilenameEnc(e.target.value as 'standard' | 'obfuscate' | 'off')}
                                            className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm disabled:opacity-60 disabled:cursor-not-allowed"
                                        >
                                            <option value="standard">{t('aerocrypt.filenameEncOption.standard')}</option>
                                            <option value="obfuscate">{t('aerocrypt.filenameEncOption.obfuscate')}</option>
                                            <option value="off">{t('aerocrypt.filenameEncOption.off')}</option>
                                        </select>
                                        <Checkbox
                                            checked={aeroCryptDirNameEnc}
                                            onChange={setAeroCryptDirNameEnc}
                                            disabled={overlayFieldsLocked}
                                            label={t('aerocrypt.directoryNameEncryption')}
                                            labelClassName="text-xs"
                                        />
                                    </>
                                )}
                                {/* C-EDIT-GUARD: kind + credentials derive the keys directly, so
                                    they are immutable once the overlay holds data. */}
                                <p className={`text-xs ${overlayFieldsLocked ? 'text-amber-600 dark:text-amber-400' : 'text-gray-500 dark:text-gray-400'}`}>
                                    {overlayFieldsLocked ? t('aerocryptProfile.lockedNote') : t('aerocryptProfile.immutableWarn')}
                                </p>
                                {overlayNewlyBound && (
                                    <p className="text-xs text-amber-600 dark:text-amber-400">{t('aerocryptProfile.addToExistingWarn')}</p>
                                )}
                                </>)}
                                <p className="text-xs text-gray-500 dark:text-gray-400">{t('aerocryptProfile.scopeHint')}</p>
                            </div>
                        )}
                        </div>
                        </div>
                        )}
                    </div>
                )}
                {/* Total storage (manual): optional cap for backends with no
                    quota API (raw FTP/FTPS/SFTP, most S3/WebDAV) or that
                    expose USED but not TOTAL (Backblaze B2). The provider API
                    total always wins; this is only the fallback so the My
                    Servers usage bar and % can render (item 4a). Hidden for
                    backends that already report their own quota (native-API
                    providers, and Koofr even over WebDAV via its REST API):
                    the manual cap and the used-storage scan are pointless
                    noise there. */}
                {!providerServesQuota(
                    connectionParams.protocol,
                    activeProviderId,
                    connectionParams.server,
                    connectionParams.options,
                ) && (
                <ManualStorageField
                    key={`mtb-${editingProfileId || 'new'}`}
                    valueBytes={connectionParams.options?.manualTotalBytes}
                    onChange={(bytes) => {
                        const opts = { ...(connectionParams.options || {}) };
                        if (bytes) opts.manualTotalBytes = bytes;
                        else delete opts.manualTotalBytes;
                        onConnectionParamsChange({ ...connectionParams, options: opts });
                    }}
                    label={t('connection.manualTotalStorage')}
                    hint={t('connection.manualTotalStorageHint')}
                />
                )}
                {/* The opt-in used-storage scan is only meaningful for backends
                    that do NOT report their own quota. MEGAcmd now serves its
                    real quota via mega-df on every connect (run unconditionally
                    as part of the daemon warm-up), so the checkbox was inert
                    noise there and is no longer shown (#275). */}
                {!providerServesQuota(
                    connectionParams.protocol,
                    activeProviderId,
                    connectionParams.server,
                    connectionParams.options,
                ) && (
                    <div>
                        <Checkbox
                            checked={!!connectionParams.options?.autoScanUsedOnConnect}
                            onChange={(checked) => {
                                const opts = { ...(connectionParams.options || {}) };
                                if (checked) {
                                    opts.autoScanUsedOnConnect = true;
                                } else {
                                    delete opts.autoScanUsedOnConnect;
                                }
                                onConnectionParamsChange({ ...connectionParams, options: opts });
                            }}
                            label={t('connection.autoScanUsedOnConnect')}
                            labelClassName="text-sm"
                        />
                        <p className="mt-1 text-xs text-gray-400 dark:text-gray-500">
                            {t('connection.autoScanUsedOnConnectHint')}
                        </p>
                    </div>
                )}
                {/* Action Buttons. Issue #215: mode switch in edit takes
                    over the footer with Save-as-new + Convert when the
                    operator picked a different surface of the same group. */}
                {hideSaveButton ? null : modeChanged && editingProfileId ? (
                    renderModeChangedFooter()
                ) : (
                    <div className={(showCancelSaveAsNew || cancelOverride) ? 'flex gap-2' : 'pt-2'}>
                        {showCancelSaveAsNew && editingProfileId && (
                            <button onClick={handleCancelEditAndClose} className="px-4 py-3 bg-gray-200 dark:bg-gray-700 text-gray-700 dark:text-gray-300 font-medium rounded-lg hover:bg-gray-300 dark:hover:bg-gray-600 transition-colors" title={t('connection.cancelEditing')}>
                                <X size={20} />
                            </button>
                        )}
                        {showCancelSaveAsNew && editingProfileId && (
                            <button onClick={() => whileSaving(handleSaveAsNew)} disabled={remotePathEscapesOverlay || overlaySaveBlocked} className="px-4 py-3 bg-green-600 hover:bg-green-700 text-white font-medium rounded-lg transition-colors flex items-center gap-2 disabled:opacity-50 disabled:cursor-not-allowed" title={t('connection.saveAsNew')}>
                                <Copy size={18} />
                            </button>
                        )}
                        {cancelOverride && (
                            <button onClick={cancelOverride} className="px-4 py-3 bg-gray-200 dark:bg-gray-700 text-gray-700 dark:text-gray-300 font-medium rounded-lg hover:bg-gray-300 dark:hover:bg-gray-600 transition-colors flex items-center gap-2" title={t('common.cancel')}>
                                <X size={20} /> {t('common.cancel')}
                            </button>
                        )}
                        <button
                            data-form-save={savesProfile && !signInEdited ? true : undefined}
                            onClick={saveOverride || handleConnectAndSave}
                            disabled={saveOverride ? (loading || btnDisabled) : (loading || btnDisabled || overlaySaveBlocked || remotePathEscapesOverlay)}
                            className={`${(showCancelSaveAsNew || cancelOverride) ? 'flex-1' : 'w-full'} py-3 rounded-lg font-medium text-white cursor-pointer active:scale-[0.98] transition-all flex items-center justify-center gap-2 shadow-[0_1px_3px_rgba(0,0,0,0.08)] dark:shadow-[0_1px_3px_rgba(0,0,0,0.3)] disabled:opacity-50 ${loading ? 'bg-gray-400 !cursor-not-allowed' : buttonColorClass}`}
                        >
                            {loading ? (
                                <><div className="w-5 h-5 border-2 border-white/30 border-t-white rounded-full animate-spin" /> {t('connection.connecting')}</>
                            ) : buttonText ? buttonText : (
                                editingProfileId ? <><Save size={18} /> {t('common.save')}</> :
                                saveConnection ? <><Save size={18} /> {t('common.save')}</> :
                                t('common.connect')
                            )}
                        </button>
                    </div>
                )}
                {/* E2E note */}
                {showE2ENote && (
                    <p className="text-center text-xs text-gray-400 flex items-center justify-center gap-1.5">
                        <Lock size={12} /> {t(showE2ENote)}
                    </p>
                )}
            </div>
        );
    };

    /**
     * Persist a peer-card edit (My Servers). The shared AeroShareHandshakeBody
     * owns the EDIT form (so it stays identical to the ADD form); it hands the
     * updated friend name / local folder / icon back here, and we merge them
     * onto the existing saved profile. No drive re-import: editing a received
     * connection only changes local metadata + the replica path
     * (options.peerLocalFolder). Friend name drives both the card title and the
     * saved alias (the old redundant Connection-name field is gone).
     */
    const savePeerEditedProfile = async (v: { alias: string; localFolder: string; customIconUrl?: string }) => {
        const id = editingProfileId ?? editingProfile?.id;
        if (!id) return;
        const { profiles: servers, userId: profilesUserId, revision: profilesRevision } = await readSavedServerProfilesForWrite();
        if (!servers.some(s => s.id === id)) throw new Error(t('toast.serverNotFound'));
        const alias = v.alias.trim();
        const updated = servers.map((s) => s.id === id ? {
            ...s,
            name: alias || s.name,
            username: alias || s.username,
            customIconUrl: v.customIconUrl,
            options: { ...(s.options || {}), peerLocalFolder: v.localFolder },
        } : s);
        const stored = await storeSavedServerProfiles(updated, false, profilesUserId, profilesRevision);
        setSavedServersUpdate(Date.now());
        const saved = stored.find((s) => s.id === id);
        if (saved) {
            logActivity('PROFILE_SAVE', `Profile updated: "${saved.name}"`, 'success', `profileId=${saved.id}`);
        }
    };

    // Card width: wider for 2-column protocols, narrower for single-column providers
    const twoColProtocols = ['ftp', 'ftps', 'sftp', 'scp', 's3', 'webdav', 'azure', 'filen', 'internxt', 'koofr', 'opendrive', 'kdrive', 'immich', 'twake', 'imagekit', 'uploadcare', 'cloudinary', 'filelu', 'drime', 'dosya', 'jottacloud', 'backblaze',
        // #215 harmonization: OAuth clouds are now two-column too, so they get the
        // same wide card (max-w-4xl) as the rest instead of the narrow single-column one.
        'googledrive', 'googlephotos', 'dropbox', 'onedrive', 'box', 'pcloud', 'zohoworkdrive', 'yandexdisk', 'fourshared', 'swift',
        // #369: MEGA API/CMD now uses the two-column layout too, so the wide
        // card gives the MEGA MODES bar room and its S4 tab no longer wraps.
        'mega',
        // Proton Drive follows the MEGA / Filen layout: setup on the left.
        'proton'];
    const isTwoColumnProtocol = protocol && twoColProtocols.includes(protocol);
    const cardMaxW = isTwoColumnProtocol ? 'max-w-4xl' : 'max-w-lg';

    // Quick Connect header data (logo, name, description, Docs link).
    // Hoisted so the description can render as a full-width badge on the
    // left while logo, name and Docs stay in the top-right corner.
    const qcHeader = (() => {
        const PROTOCOL_DISPLAY: Record<string, { name: string; desc?: string }> = {
            pixelunion: { name: 'PixelUnion', desc: t('protocol.discoverPixelUnion') },
            immich: { name: 'Immich', desc: t('protocol.discoverImmich') },
        };
        const pid = connectionParams.providerId || '';
        // When the active config belongs to a mode
        // group (Koofr/OpenDrive/...), the header
        // (logo+name+description+Docs link) is the
        // group's canonical one for EVERY tab, so it
        // no longer flickers between a full WebDAV
        // preset header and a linkless native
        // fallback. selectedProvider still drives the
        // form fields / connection config.
        const modeHeader = resolveModeHeader(connectionParams.providerId, connectionParams.protocol, t);
        const headerProv = modeHeader?.providerId
            ? (getProviderById(modeHeader.providerId) || selectedProvider)
            : selectedProvider;
        const logoId = modeHeader?.providerId || selectedProviderId || pid || protocol || '';
        const LogoComponent = PROVIDER_LOGOS[logoId];
        const display = PROTOCOL_DISPLAY[pid] || PROTOCOL_DISPLAY[protocol || ''];
        const providerName = modeHeader?.name || headerProv?.name || display?.name || (protocol === 'mtp' ? t('protocol.mtpName') : protocolDisplayName(protocol || '')) || protocol?.toUpperCase() || '';
        // Description fallback: registry > PROTOCOL_DISPLAY > i18n protocol.<protocol>Desc
        const tryProtocolDesc = (key: string): string | undefined => {
            if (!key) return undefined;
            const i18nKey = `protocol.${key}Desc`;
            const v = t(i18nKey);
            return v && v !== i18nKey ? v : undefined;
        };
        // Short description (shown in the header under logo on right).
        // Mode-group neutral description wins: the
        // canonical preset's text can be protocol-
        // specific (e.g. OpenDrive WebDAV preset says
        // "...via WebDAV"), wrong for the API tab (#270).
        const shortDesc = modeHeader?.description
            || headerProv?.description
            || display?.desc
            || tryProtocolDesc(pid)
            || tryProtocolDesc(protocol || '');

        // Specific Discover/Add-Services card description (shown in the info badge).
        // For multi-connector providers (MEGA, Filen, Proton, Koofr...), this resolves
        // the specific card description for the active connector/preset.
        const cardDesc = getDiscoverCardDescription(selectedProviderId || pid, protocol, t)
            || headerProv?.description
            || shortDesc;

        // When the card description is identical to the header short description,
        // omit the badge to avoid repeating the exact same text twice.
        const normalize = (s?: string) => s ? s.trim().toLowerCase().replace(/[.:\s]+/g, ' ') : '';
        const showCardBadge = Boolean(cardDesc && (!shortDesc || normalize(cardDesc) !== normalize(shortDesc)));

        // Docs link on every Quick Connect page (#270):
        // prefer the per-provider AeroFTP docs page, fall
        // back to the provider's own help URL, then the
        // providers index so a link always renders.
        const docsUrl = getProviderDocsUrl(modeHeader?.providerId || selectedProviderId || pid, protocol)
            || headerProv?.helpUrl
            || PROVIDER_DOCS_INDEX;
        // The provider's own page about AeroFTP, when it publishes one.
        // Blomp's guide belongs to its auth URL: a Blomp form repointed to
        // another Keystone keeps its preset id until save, and must not link it.
        const guideProviderId = modeHeader?.providerId || selectedProviderId || pid;
        const guideUrl = guideProviderId === 'blomp'
            && !isBlompAuthUrl(swiftServerOrPresetDefault(connectionParams.server, guideProviderId))
            ? undefined
            : getProviderGuideUrl(guideProviderId);
        return { LogoComponent, providerName, shortDesc, cardDesc, showCardBadge, docsUrl, guideUrl, serverVersion: supportedServerVersion(logoId) };
    })();

    return (
        <>
        <CopyableFormFields enabled={active && !!editingProfileId} className={`w-full mx-auto relative z-10 ${cardMaxW}`}>
            <div ref={formBodyRef}>
                {/* Quick Connect */}
                <div className="min-w-0 w-full overflow-hidden bg-white dark:bg-gray-800 rounded-lg border border-gray-100 dark:border-gray-700/50 shadow-[0_1px_3px_rgba(0,0,0,0.08)] dark:shadow-[0_1px_3px_rgba(0,0,0,0.3)] p-6">
                    {/* Header: title and the "Connect to X" subtitle */}
                    <div className="mb-4">
                        <div className="flex items-start justify-between">
                            <div>
                                <h2 className="text-xl font-semibold">{t('connection.quickConnect')}</h2>
                                {(() => {
                                    // Keep the "Connect to X" subtitle in sync
                                    // with the canonical group header so it
                                    // does not vanish on the preset-less
                                    // native tab.
                                    const mh = resolveModeHeader(connectionParams.providerId, connectionParams.protocol, t);
                                    const name = mh?.name
                                        || (mh?.providerId ? getProviderById(mh.providerId)?.name : undefined)
                                        || selectedProvider?.name;
                                    return name ? (
                                        <p className="text-xs text-gray-500 dark:text-gray-400 mt-1">{t('connection.connectTo', { provider: name })}</p>
                                    ) : null;
                                })()}
                            </div>
                            {(() => {
                                const { LogoComponent, providerName, docsUrl, guideUrl } = qcHeader;
                                if (!LogoComponent && !providerName) return null;
                                return (
                                    <div className="flex flex-col items-end gap-0.5">
                                        <div className="flex items-center gap-2 text-sm text-gray-500 dark:text-gray-400">
                                            {/* Grouped like every other link row: this row is
                                                gap-2, which would stack on top of the button's own
                                                margin and leave the copy visibly further from Docs
                                                than everywhere else in the app. */}
                                            <span className="inline-flex items-center shrink-0">
                                                <a
                                                    href={docsUrl}
                                                    target="_blank"
                                                    rel="noopener noreferrer"
                                                    className="inline-flex items-center gap-1 text-xs text-blue-500 hover:text-blue-600 dark:text-blue-400 dark:hover:text-blue-300"
                                                >
                                                    <ExternalLink size={10} />
                                                    {t('connection.docs')}
                                                </a>
                                                <CopyLinkButton url={docsUrl} />
                                            </span>
                                            {guideUrl && (
                                                <span className="inline-flex items-center shrink-0">
                                                    <a
                                                        href={guideUrl}
                                                        target="_blank"
                                                        rel="noopener noreferrer"
                                                        className="inline-flex items-center gap-1 text-xs text-blue-500 hover:text-blue-600 dark:text-blue-400 dark:hover:text-blue-300"
                                                    >
                                                        <ExternalLink size={10} />
                                                        {t('connection.providerGuide', { provider: providerName })}
                                                    </a>
                                                    <CopyLinkButton url={guideUrl} />
                                                </span>
                                            )}
                                            {LogoComponent && <LogoComponent size={20} />}
                                            <span className="font-medium">{providerName}</span>
                                            {qcHeader.serverVersion && (
                                                <span className="inline-flex items-center gap-1 rounded-full bg-green-100 px-2 py-0.5 text-[10px] font-medium text-green-700 dark:bg-green-900/40 dark:text-green-300">
                                                    <Check size={10} />
                                                    {t('connection.supportsServerVersion', { version: qcHeader.serverVersion })}
                                                </span>
                                            )}
                                        </div>
                                        {qcHeader.shortDesc && (
                                            <span className="text-[11px] text-gray-400 dark:text-gray-500 max-w-md text-right leading-tight">{qcHeader.shortDesc}</span>
                                        )}
                                    </div>
                                );
                            })()}
                        </div>
                        {qcHeader.showCardBadge && qcHeader.cardDesc && (
                            // Full provider description from Add Services cards, shown when
                            // it provides distinct detail beyond the short header text.
                            <div className="mt-3 flex items-start gap-2 rounded-md border border-blue-100 dark:border-blue-500/20 bg-blue-50/60 dark:bg-blue-500/10 px-3 py-2 text-xs leading-snug text-gray-600 dark:text-gray-300">
                                <Info size={14} className="mt-px shrink-0 text-blue-500 dark:text-blue-400" />
                                <span>{qcHeader.cardDesc}</span>
                            </div>
                        )}
                    </div>
                    <div className="space-y-3">
                        {/* Account-wide mode credentials affect which protocol can
                            be selected, so keep this directly above the selector;
                            quota controls stay inside the form below it (#369). */}
                        {showPersistCheckbox && (
                            <div>
                                <Checkbox
                                    checked={persistModeCredentials}
                                    onChange={setPersistModeCredentials}
                                    label={t('connection.persistModeCredentials')}
                                    labelClassName="text-sm"
                                />
                                <p className="mt-1 text-xs text-gray-400 dark:text-gray-500">
                                    {t('connection.persistModeCredentialsHint')}
                                </p>
                            </div>
                        )}
                        {/* Protocol Selector: only while editing a switchable protocol (FTP/FTPS/SFTP/SCP) */}
                        {(editingProfileId && SWITCHABLE_PROTOCOLS.includes(protocol as ProviderType)) && (
                        <ProtocolSelector
                            value={protocol}
                            onChange={handleProtocolChange}
                            disabled={loading}
                            transportInsecure={['insecure', 'local'].includes(connectionSecurity({ ...connectionParams, protocol })?.level ?? '')}
                            allowedProtocols={editingProfileId && SWITCHABLE_PROTOCOLS.includes(protocol as ProviderType) ? SWITCHABLE_PROTOCOLS : undefined}
                        />
                        )}

                        {/* Z.4.5 R2 generalized: provider mode tabs render when
                            the active preset/protocol belongs to a registered
                            mode group (FileLu, Filen, ...). Lets the operator
                            swap surfaces (Native API, Rsync, WebDAV, S3, FTP,
                            local bridges) without leaving Connect. Mode groups
                            are declared in `providerModeGroups.tsx`.

                            Issue #215: in edit mode, mode switching is now
                            ALLOWED for all groups. `handleProtocolChange`
                            keeps edit mode when both old and new belong to
                            the same group, and the footer offers Save-as-new
                            / Convert. Earlier readOnly lock removed. */}
                        <ProviderModeTabs
                            activeProviderId={selectedProviderId || connectionParams.providerId}
                            activeProtocol={protocol}
                            activeOptions={connectionParams.options}
                            readOnly={false}
                            onSwitchMode={(newProtocol, newProviderId, modeOptions) => {
                                // Proton Drive's API and CLI tabs share the `proton`
                                // protocol: the tab is the client, kept in `proton_mode`.
                                if (newProtocol === 'proton' && protocol === 'proton') {
                                    const options = { ...(connectionParams.options || {}) };
                                    delete options.proton_mode;
                                    clearProtonSignInError();
                                    onConnectionParamsChange({
                                        ...connectionParams,
                                        options: { ...options, ...(modeOptions || {}) },
                                    });
                                    return;
                                }
                                handleProtocolChange(newProtocol as ProviderType, newProviderId);
                            }}
                            onBridgeSaveBlockedChange={setBridgeSaveBlocked}
                            onBridgeUiStateChange={setBridgeUiState}
                        />

                        {/* Show the form once a protocol is selected */}
                        {!protocol ? (
                            /* No protocol selected: show selection prompt + security info */
                            <div className="py-6 space-y-6">
                                <p className="text-sm text-center text-gray-500 dark:text-gray-400">{t('connection.selectProtocolPrompt')}</p>
                                {/* Security Info Box: collapsible */}
                                <div className="mx-auto max-w-sm bg-gradient-to-br from-emerald-50 to-teal-50 dark:from-emerald-900/20 dark:to-teal-900/20 border border-emerald-200 dark:border-emerald-800 rounded-lg overflow-hidden">
                                    <button
                                        type="button"
                                        onClick={() => setSecurityInfoOpen(!securityInfoOpen)}
                                        className="w-full flex items-center gap-2 p-3 hover:bg-emerald-100/50 dark:hover:bg-emerald-800/20 transition-colors"
                                    >
                                        <Shield className="w-4 h-4 text-emerald-600 dark:text-emerald-400" />
                                        <h4 className="font-semibold text-emerald-800 dark:text-emerald-300 text-xs">{t('connection.securityTitle')}</h4>
                                        <ChevronDown size={14} className={`ml-auto text-emerald-600 dark:text-emerald-400 transition-transform duration-200 ${securityInfoOpen ? 'rotate-180' : ''}`} />
                                    </button>
                                    <div className={`grid transition-all duration-200 ${securityInfoOpen ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
                                        <div className="overflow-hidden">
                                            <ul className="space-y-1.5 text-xs text-emerald-700 dark:text-emerald-300 px-3 pb-3">
                                                <li className="flex items-start gap-2">
                                                    <Check size={12} className="mt-0.5 flex-shrink-0 text-emerald-500" />
                                                    <span>{t('connection.securityKeyring')}</span>
                                                </li>
                                                <li className="flex items-start gap-2">
                                                    <Check size={12} className="mt-0.5 flex-shrink-0 text-emerald-500" />
                                                    <span>{t('connection.securityNoSend')}</span>
                                                </li>
                                                <li className="flex items-start gap-2">
                                                    <Check size={12} className="mt-0.5 flex-shrink-0 text-emerald-500" />
                                                    <span>{t('connection.securityTLS')}</span>
                                                </li>
                                            </ul>
                                        </div>
                                    </div>
                                </div>
                            </div>
                        ) : isAeroCloudProvider(protocol) ? (
                            /* AeroCloud - show status or setup */
                            <div className="py-4 space-y-4">
                                {aeroCloudLoading ? (
                                    <div className="text-center py-8">
                                        <div className="animate-spin w-8 h-8 border-2 border-sky-500 border-t-transparent rounded-full mx-auto"></div>
                                        <p className="text-sm text-gray-500 mt-2">{t('connection.loadingAerocloud')}</p>
                                    </div>
                                ) : aeroCloudConfig?.enabled ? (
                                    /* Already configured - show status */
                                    <div className="space-y-4">
                                        <div className="flex items-center gap-3 p-3 bg-gradient-to-r from-sky-50 to-blue-50 dark:from-sky-900/30 dark:to-blue-900/30 border border-sky-200 dark:border-sky-700 rounded-lg">
                                            <div className="w-12 h-12 bg-gradient-to-br from-sky-400 to-blue-500 rounded-lg flex items-center justify-center shadow">
                                                <Cloud className="w-6 h-6 text-white" />
                                            </div>
                                            <div className="flex-1 min-w-0">
                                                <div className="flex items-center gap-2">
                                                    <h3 className="font-semibold">{aeroCloudConfig.cloud_name || 'AeroCloud'}</h3>
                                                    <span className="flex items-center gap-1 text-xs bg-green-100 dark:bg-green-900 text-green-700 dark:text-green-300 px-2 py-0.5 rounded-full">
                                                        <Check size={10} /> {t('connection.active')}
                                                    </span>
                                                </div>
                                                <p className="text-xs text-gray-500 truncate">{aeroCloudConfig.server_profile}</p>
                                            </div>
                                        </div>

                                        {/* Quick info */}
                                        <div className="grid grid-cols-2 gap-3 text-sm">
                                            <div className="p-2 bg-gray-50 dark:bg-gray-700/50 rounded-lg">
                                                <div className="flex items-center gap-1.5 text-gray-500 dark:text-gray-400 text-xs mb-1">
                                                    <Folder size={12} /> {t('connection.localFolder')}
                                                </div>
                                                <p className="truncate text-xs font-medium" title={aeroCloudConfig.local_folder}>
                                                    {aeroCloudConfig.local_folder.split(/[\\/]/).pop() || aeroCloudConfig.local_folder}
                                                </p>
                                            </div>
                                            <div className="p-2 bg-gray-50 dark:bg-gray-700/50 rounded-lg">
                                                <div className="flex items-center gap-1.5 text-gray-500 dark:text-gray-400 text-xs mb-1">
                                                    <Clock size={12} /> {t('connection.syncInterval')}
                                                </div>
                                                <p className="text-xs font-medium">{t('common.minutesCount', { count: Math.round(aeroCloudConfig.sync_interval_secs / 60) })}</p>
                                            </div>
                                        </div>

                                        {/* Actions */}
                                        <div className="flex gap-2">
                                            <button
                                                onClick={onOpenCloudPanel}
                                                className="flex-1 flex items-center justify-center gap-2 px-4 py-2.5 bg-gradient-to-r from-sky-500 to-blue-600 text-white font-medium rounded-lg hover:from-sky-600 hover:to-blue-700 transition-all"
                                            >
                                                <Settings size={16} /> {t('connection.manageAerocloud')}
                                            </button>
                                        </div>

                                        <p className="text-xs text-center text-gray-400">
                                            {t('connection.aerocloudConfigured')}
                                        </p>
                                    </div>
                                ) : (
                                    /* Not configured - show setup prompt */
                                    <div className="text-center space-y-4">
                                        <div className="w-16 h-16 mx-auto bg-gradient-to-br from-sky-400 to-blue-500 rounded-2xl flex items-center justify-center shadow-lg">
                                            <Cloud className="w-8 h-8 text-white" />
                                        </div>
                                        <div>
                                            <h3 className="font-semibold text-lg">{t('connection.aerocloudTitle')}</h3>
                                            <p className="text-sm text-gray-500 dark:text-gray-400 mt-1">
                                                {t('connection.aerocloudDesc')}
                                            </p>
                                        </div>
                                        <button
                                            onClick={onOpenCloudPanel}
                                            className="px-6 py-3 bg-gradient-to-r from-sky-500 to-blue-600 text-white font-medium rounded-lg hover:from-sky-600 hover:to-blue-700 transition-all shadow-lg hover:shadow-xl"
                                        >
                                            {t('connection.configureAerocloud')}
                                        </button>
                                        <p className="text-xs text-gray-400">
                                            {t('connection.aerocloudHelp')}
                                        </p>
                                    </div>
                                )}
                            </div>
                        ) : isFourSharedProvider(protocol) ? (
                            <FourSharedConnect
                                onFieldsEdited={reportSignInFields}
                                tokenProfileId={fourSharedTokenProfileId}
                                disabled={remotePathEscapesOverlay || overlaySaveBlocked}
                                rightColumn={renderRightColumn(
                                    editingProfileId
                                        ? {
                                            disabled: !oauthEditHasChanges() || remotePathEscapesOverlay || overlaySaveBlocked,
                                            buttonColorClass: 'bg-green-600 hover:bg-green-700',
                                            hideSaveButton: false,
                                            saveOverride: () => whileSaving(handleOAuthMetadataSave),
                                            cancelOverride: handleCancelEditAndClose,
                                            buttonText: (<><Save size={18} /> {t('common.save')}</>),
                                        }
                                        : { disabled: false, buttonColorClass: '', hideSaveButton: true },
                                )}
                                onConnected={afterBackendSwap(async (handOff, displayName: string) => {
                                    if (remotePathEscapesOverlay || overlaySaveBlocked) return;
                                    let connectedSavedId: string | undefined = editingProfileId || undefined;
                                    if (saveConnection) {
                                        const profilesRead = await readProfilesForSave();
                                        if (!profilesRead) return;
                                        const { profiles: existingServers, userId: profilesUserId, revision: profilesRevision } = profilesRead;
                                        const credentials = createProfileCredentialJournal(invoke);
                                        const saveName = connectionName || displayName;
                                        const editTarget = editingProfileId ? existingServers.find(s => s.id === editingProfileId) : undefined;
                                        if (editingProfileId && !editTarget) {
                                            setGitHubAlert({ title: t('toast.saveFailed'), message: t('toast.serverNotFound'), type: 'error' });
                                            return;
                                        }
                                        const duplicate = editTarget || existingServers.find(s => s.name === saveName && s.protocol === protocol);
                                        if (!duplicate) {
                                            // The id this attempt signed in under, so its token is the profile's.
                                            const newId = fourSharedTokenProfileId;
                                            const overlayFields = await aeroCryptOverlayFields(newId, undefined, undefined, undefined, credentials.write);
                                            const newServer: ServerProfile = {
                                                id: newId,
                                                name: saveName,
                                                host: displayName,
                                                port: 443,
                                                username: '',
                                                password: '',
                                                protocol: protocol as ProviderType,
                                                initialPath: quickConnectDirs.remoteDir || '/',
                                                localInitialPath: quickConnectDirs.localDir,
                                                customIconUrl: customIconForSave,
                                                ...overlayFields,
                                            };
                                            const newServers = [...existingServers, newServer];
                                            if (!(await persistProfilesForSave(newServers, credentials, profilesUserId, profilesRevision))) return;
                                            connectedSavedId = newId;
                                            // That id is a profile's now: the next new one takes another.
                                            if (!editingProfileId) setPendingFourSharedProfileId(newFourSharedProfileId());
                                        } else {
                                            const overlayFields = await aeroCryptOverlayFields(duplicate.id, duplicate.hasStoredAeroCryptPassword, duplicate.hasStoredAeroCryptSalt, duplicate.hasStoredAeroCryptKeyfilePath, credentials.write);
                                            const updated = existingServers.map(s => s.id === duplicate.id ? {
                                                ...s,
                                                name: saveName || s.name,
                                                initialPath: editingProfileId ? quickConnectDirs.remoteDir : (quickConnectDirs.remoteDir || s.initialPath),
                                                localInitialPath: quickConnectDirs.localDir,
                                                customIconUrl: editingProfileId ? customIconForSave : (customIconForSave ?? s.customIconUrl),
                                                ...overlayFields,
                                            } : s);
                                            if (!(await persistProfilesForSave(updated, credentials, profilesUserId, profilesRevision))) return;
                                            // Saved onto another profile of that name: the token this attempt
                                            // signed in under moves to it, inside the vault.
                                            if (duplicate.id !== fourSharedTokenProfileId) {
                                                await invoke('fourshared_adopt_tokens', { fromProfileId: fourSharedTokenProfileId, toProfileId: duplicate.id });
                                            }
                                            connectedSavedId = duplicate.id;
                                        }
                                    }
                                    handOff(connectedSavedId ? { ...connectionParams, protocol: protocol as ProviderType, savedServerId: connectedSavedId } : undefined);
                                })}
                            />
                        ) : isOAuthProvider(protocol) ? (
                            <OAuthConnect
                                onFieldsEdited={reportSignInFields}
                                disabled={remotePathEscapesOverlay || overlaySaveBlocked}
                                provider={protocol as 'googledrive' | 'googlephotos' | 'dropbox' | 'onedrive' | 'box' | 'pcloud' | 'zohoworkdrive' | 'yandexdisk'}
                                initialLocalPath={quickConnectDirs.localDir}
                                onLocalPathChange={(path) => onQuickConnectDirsChange({ ...quickConnectDirs, localDir: path })}
                                rightColumn={renderRightColumn(
                                    editingProfileId
                                        ? {
                                            disabled: !oauthEditHasChanges() || remotePathEscapesOverlay || overlaySaveBlocked,
                                            buttonColorClass: 'bg-green-600 hover:bg-green-700',
                                            hideSaveButton: false,
                                            saveOverride: () => whileSaving(handleOAuthMetadataSave),
                                            cancelOverride: handleCancelEditAndClose,
                                            buttonText: (<><Save size={18} /> {t('common.save')}</>),
                                        }
                                        : { disabled: false, buttonColorClass: '', hideSaveButton: true },
                                )}
                                saveConnection={saveConnection}
                                onSaveConnectionChange={setSaveConnection}
                                connectionName={connectionName}
                                onConnectionNameChange={setConnectionName}
                                isEditing={!!editingProfileId}
                                onConnected={afterBackendSwap(async (handOff, displayName: string, extraOptions?: { region?: string }) => {
                                    // #369: same anchor-escape rule as the other save
                                    // paths. Edit mode implies saveConnection=true, so
                                    // completing the OAuth sign-in would persist the
                                    // escaping Remote Path + overlay fields below even
                                    // though the footer Save is disabled in this state.
                                    // The overlay gate applies as on every save path.
                                    if (remotePathEscapesOverlay || overlaySaveBlocked) return;
                                    // The saved profile id this live OAuth connection maps to. Seeded
                                    // from editingProfileId (edit mode) so the connect carries a
                                    // savedServerId even when several accounts share the provider:
                                    // connectToFtp's provider-unique linkage fallback bails with 2+
                                    // same-provider profiles, which left an OAuth crypt-overlay
                                    // profile's binding unresolved (getProfileOverlayHint = null) so
                                    // the overlay never auto-unlocked from the form (only the card
                                    // path, which always has the id, worked).
                                    let connectedSavedId: string | undefined = editingProfileId || undefined;
                                    // Save OAuth connection if requested
                                    if (saveConnection) {
                                        const profilesRead = await readProfilesForSave();
                                        if (!profilesRead) return;
                                        const { profiles: existingServers, userId: profilesUserId, revision: profilesRevision } = profilesRead;
                                        const credentials = createProfileCredentialJournal(invoke);
                                        const saveName = connectionName || displayName;
                                        // Prefer editingProfileId match to support rename (user changed the name in edit mode)
                                        const editTarget = editingProfileId ? existingServers.find(s => s.id === editingProfileId) : undefined;
                                        const duplicate = editTarget || existingServers.find(s => s.name === saveName && s.protocol === protocol);
                                        if (!duplicate) {
                                            const newId = `srv_${Date.now()}_${Math.random().toString(36).substr(2, 9)}`;
                                            const overlayFields = await aeroCryptOverlayFields(newId, undefined, undefined, undefined, credentials.write);
                                            const newServer: ServerProfile = {
                                                id: newId,
                                                name: saveName,
                                                host: displayName,
                                                port: 443,
                                                username: '',
                                                password: '',
                                                protocol: protocol as ProviderType,
                                                initialPath: quickConnectDirs.remoteDir || '/',
                                                localInitialPath: quickConnectDirs.localDir,
                                                customIconUrl: customIconForSave,
                                                ...overlayFields,
                                                ...(extraOptions?.region && { options: { region: extraOptions.region } }),
                                            };
                                            const newServers = [...existingServers, newServer];
                                            if (!(await persistProfilesForSave(newServers, credentials, profilesUserId, profilesRevision))) return;
                                            connectedSavedId = newId;
                                        } else {
                                            const overlayFields = await aeroCryptOverlayFields(duplicate.id, duplicate.hasStoredAeroCryptPassword, duplicate.hasStoredAeroCryptSalt, duplicate.hasStoredAeroCryptKeyfilePath, credentials.write);
                                            const updated = existingServers.map(s =>
                                                s.id === duplicate.id ? {
                                                    ...s,
                                                    name: saveName || s.name,
                                                    initialPath: editingProfileId ? quickConnectDirs.remoteDir : (quickConnectDirs.remoteDir || s.initialPath),
                                                    localInitialPath: quickConnectDirs.localDir,
                                                    customIconUrl: editingProfileId ? customIconForSave : (customIconForSave ?? s.customIconUrl),
                                                    ...overlayFields,
                                                    lastConnected: new Date().toISOString(),
                                                    ...(extraOptions?.region && { options: { ...s.options, region: extraOptions.region } }),
                                                } : s
                                            );
                                            if (!(await persistProfilesForSave(updated, credentials, profilesUserId, profilesRevision))) return;
                                            connectedSavedId = duplicate.id;
                                        }
                                    }
                                    // Pass the resolved saved id so the connect links to THIS profile
                                    // (and unlocks its crypt overlay) regardless of how many accounts
                                    // share the provider. No id (fresh unsaved connect) keeps the old
                                    // no-arg behaviour + provider-unique linkage fallback.
                                    handOff(connectedSavedId ? { ...connectionParams, protocol: protocol as ProviderType, savedServerId: connectedSavedId } : undefined);
                                })}
                            />
                        ) : isPeer && !editingProfileId && !editingProfile ? (
                            /* AeroShare peer-ADD (reached via the Discover tile ->
                               onSelectProvider('peer')): render the SHARED handshake body
                               instead of the credential cascade, so add/edit feel like any
                               other server but reuse ONE form. -mx-6 -mb-6 cancels the card
                               padding so the body sits edge-to-edge like in the modal.
                               onClose -> onFormSaved closes the form tab, returns to My
                               Servers and refreshes the list (the saved friend appears as a
                               card). "Connect now" is intentionally omitted here: peer-add
                               behaves like every other server (save -> appears -> Connect).
                               Peer-EDIT (editingProfileId set) keeps the peer-aware form below. */
                            <div className="-mx-6 -mb-6">
                                <AeroShareHandshakeBody
                                    variant="page"
                                    initialMode="receive"
                                    receiveOnly
                                    onCloseGuardChange={reportOwnFields}
                                    onClose={() => { onFormSaved?.(); }}
                                />
                            </div>
                        ) : isPeer ? (
                            /* AeroShare peer-EDIT (editingProfileId / editingProfile set):
                               the ADD branch above already handled the !editing case, so
                               reaching here means we are editing a received connection.
                               Reuse the SAME AeroShareHandshakeBody in edit mode so the
                               edit form is identical to the add form (labels, violet
                               Server Icon, styling). The body owns the form; persistence
                               of the saved profile stays here via onSaveEdit. -mx-6 -mb-6
                               cancels the card padding so it sits edge-to-edge like add. */
                            <div className="-mx-6 -mb-6">
                                <AeroShareHandshakeBody
                                    variant="page"
                                    editConnection={{
                                        afid: connectionParams.server || editingProfile?.host || '',
                                        alias: connectionName || editingProfile?.name || connectionParams.username || '',
                                        localFolder: connectionParams.options?.peerLocalFolder ?? editingProfile?.options?.peerLocalFolder ?? '',
                                        customIconUrl: customIconForSave ?? editingProfile?.customIconUrl,
                                    }}
                                    onSaveEdit={(values) => whileSaving(() => savePeerEditedProfile(values))}
                                    onCloseGuardChange={reportOwnFields}
                                    onClose={() => { onFormSaved?.(); }}
                                />
                            </div>
                        ) : isMtp ? (
                            /* APPENDIX-DEVICE-PROFILES Phase 2: Portable MTP device form.
                               Detect attached phones, pick one, set default paths, save
                               deviceFingerprint. No password; connect lands in Phase 3. */
                            <div className="space-y-4 pt-1">
                                <div className="flex items-start gap-2.5 p-3 bg-amber-50/70 dark:bg-amber-900/15 border border-amber-200/60 dark:border-amber-800/40 rounded-lg text-xs text-gray-700 dark:text-gray-300">
                                    <Info size={14} className="text-amber-600 dark:text-amber-400 shrink-0 mt-0.5" />
                                    <p>{t('connection.mtpHonesty')}</p>
                                </div>

                                <div>
                                    <label className="block text-sm font-medium mb-1.5 flex items-center gap-1.5">
                                        <Usb size={14} />
                                        {t('connection.mtpDevice')}
                                    </label>
                                    <div className="flex gap-2 min-w-0">
                                        <button
                                            type="button"
                                            onClick={detectMtpDevices}
                                            disabled={mtpDetecting}
                                            className="shrink-0 px-3 py-2.5 text-sm font-medium rounded-lg bg-slate-100 dark:bg-slate-700 hover:bg-slate-200 dark:hover:bg-slate-600 border border-gray-300 dark:border-gray-600 transition-colors flex items-center gap-1.5 disabled:opacity-50"
                                        >
                                            {mtpDetecting
                                                ? <Loader2 size={14} className="animate-spin" />
                                                : <RefreshCw size={14} />}
                                            {mtpDetecting ? t('connection.mtpDetecting') : t('connection.mtpDetect')}
                                        </button>
                                        <select
                                            value={mtpSelectedDeviceId || ''}
                                            onChange={(e) => selectMtpDevice(e.target.value)}
                                            disabled={mtpDevices.length === 0}
                                            className="flex-1 min-w-0 max-w-full px-3 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm disabled:opacity-60"
                                        >
                                            <option value="">
                                                {mtpDevices.length === 0
                                                    ? t('connection.mtpSelectPlaceholderEmpty')
                                                    : t('connection.mtpSelectPlaceholder')}
                                            </option>
                                            {/* Label: displayName (serial) only. VID:PID stays in the
                                                fingerprint box below so the native option popup
                                                fits the card (live-test LT6). */}
                                            {mtpDevices.map((d) => (
                                                <option key={d.deviceId} value={d.deviceId}>
                                                    {d.displayName}
                                                    {d.serial ? ` (${d.serial})` : ''}
                                                </option>
                                            ))}
                                        </select>
                                    </div>
                                    {mtpDetectError && (
                                        <p className="text-xs text-amber-600 dark:text-amber-400 mt-1.5">{mtpDetectError}</p>
                                    )}
                                    {mtpFingerprint?.canonical && (
                                        <div className="mt-2 p-2.5 rounded-lg bg-gray-50 dark:bg-gray-700/50 border border-gray-200 dark:border-gray-600 text-xs font-mono text-gray-600 dark:text-gray-300 break-all">
                                            <span className="font-sans font-medium text-gray-500 dark:text-gray-400 mr-1.5">
                                                {t('connection.mtpFingerprint')}:
                                            </span>
                                            {mtpFingerprint.canonical}
                                        </div>
                                    )}
                                    {!mtpFingerprint?.canonical && (
                                        <p className="text-xs text-gray-500 dark:text-gray-400 mt-1.5">
                                            {t('connection.mtpSaveRequiresDevice')}
                                        </p>
                                    )}
                                </div>

                                {renderRightColumn({
                                    disabled: !mtpFingerprint?.canonical,
                                    buttonColorClass: 'bg-green-600 hover:bg-green-700',
                                    buttonText: (<><Save size={18} /> {t('common.save')}</>),
                                    remotePathPlaceholder: t('connection.mtpRemotePathPlaceholder'),
                                    connectionNameKey: connectionParams.server || mtpFingerprint?.model || t('connection.mtpDefaultName'),
                                    saveOverride: handleConnectAndSave,
                                    cancelOverride: () => { onFormSaved?.(); },
                                })}
                            </div>
                        ) : (
                            <>
                                {/* Unstable provider disclaimer (#308): warn before the
                                    accessible form when the target is flagged stable:false. */}
                                <UnstableProviderNotice provider={formProvider} />

                                {/* Connection Fields Area */}
                                {protocol === 'uploadcare' ? (
                                    /* Uploadcare Specific Form: public key + secret key */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5">{t('connection.forms.publicApiKey')}</label>
                                                <input
                                                    type="text"
                                                    value={connectionParams.username}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        username: e.target.value,
                                                        server: 'api.uploadcare.com',
                                                        port: 443,
                                                        providerId: connectionParams.providerId || selectedProviderId || 'uploadcare',
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-emerald-500 focus:border-emerald-500"
                                                    placeholder="demopublickey..."
                                                    autoFocus
                                                />
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.uploadcarePublicKeyHint')}
                                                </p>
                                            </div>
                                            <div>
                                                {renderPasswordLabel(t('connection.forms.secretApiKey'))}
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'api.uploadcare.com',
                                                            port: 443,
                                                            providerId: connectionParams.providerId || selectedProviderId || 'uploadcare',
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-emerald-500 focus:border-emerald-500"
                                                        placeholder="secret_..."
                                                    />
                                                    <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.uploadcareSecretHint', { scheme: 'Uploadcare.Simple' })}
                                                </p>
                                            </div>
                                            <div className="bg-emerald-50 dark:bg-emerald-900/10 p-3 rounded-lg border border-emerald-100 dark:border-emerald-900/30 text-xs text-emerald-800 dark:text-emerald-200">
                                                <p className="font-medium mb-1">{t('connection.forms.flatMediaLibrary')}</p>
                                                <p className="opacity-80">
                                                    {t('connection.forms.uploadcareNoFolders')}
                                                </p>
                                            </div>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.username || !connectionParams.password,
                                            buttonColorClass: 'bg-emerald-600 hover:bg-emerald-700',
                                            connectionNameKey: getSuggestedConnectionName()
                                        })}
                                    </div>
                                ) : protocol === 'imagekit' ? (
                                    /* ImageKit Specific Form: URL endpoint ID + private API key */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5">{t('connection.forms.urlEndpointId')}</label>
                                                <input
                                                    type="text"
                                                    value={connectionParams.username}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        username: e.target.value,
                                                        server: 'api.imagekit.io',
                                                        port: 443,
                                                        providerId: connectionParams.providerId || selectedProviderId || 'imagekit',
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-blue-500 focus:border-blue-500"
                                                    placeholder="your_imagekit_id"
                                                    autoFocus
                                                />
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.imagekitEndpointHint')}
                                                </p>
                                            </div>
                                            <div>
                                                {renderPasswordLabel(t('connection.forms.privateApiKey'))}
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'api.imagekit.io',
                                                            port: 443,
                                                            providerId: connectionParams.providerId || selectedProviderId || 'imagekit',
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-blue-500 focus:border-blue-500"
                                                        placeholder="private_..."
                                                    />
                                                    <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.storedVaultBasicAuth', { provider: 'ImageKit' })}
                                                </p>
                                            </div>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.username || !connectionParams.password,
                                            buttonColorClass: 'bg-blue-600 hover:bg-blue-700',
                                            connectionNameKey: getSuggestedConnectionName()
                                        })}
                                    </div>
                                ) : protocol === 'cloudinary' ? (
                                    /* Cloudinary Specific Form: cloud_name + api_key + api_secret */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5">{t('connection.forms.cloudName')}</label>
                                                <input
                                                    type="text"
                                                    value={connectionParams.options?.bucket || ''}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        server: 'api.cloudinary.com',
                                                        port: 443,
                                                        providerId: connectionParams.providerId || selectedProviderId || 'cloudinary',
                                                        options: {
                                                            ...connectionParams.options,
                                                            bucket: e.target.value.trim(),
                                                        },
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500"
                                                    placeholder="dxz9abc12"
                                                    autoFocus
                                                />
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.cloudinaryCloudNameHint')}
                                                </p>
                                            </div>
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5">{t('ai.settings.apiKey')}</label>
                                                <input
                                                    type="text"
                                                    value={connectionParams.username}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        username: e.target.value,
                                                        server: 'api.cloudinary.com',
                                                        port: 443,
                                                        providerId: connectionParams.providerId || selectedProviderId || 'cloudinary',
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500"
                                                    placeholder={t('connection.forms.apiKeyPlaceholder')}
                                                />
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.cloudinaryApiKeyHint')}
                                                </p>
                                            </div>
                                            <div>
                                                {renderPasswordLabel(t('connection.forms.apiSecret'))}
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'api.cloudinary.com',
                                                            port: 443,
                                                            providerId: connectionParams.providerId || selectedProviderId || 'cloudinary',
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500"
                                                        placeholder={t('connection.forms.apiSecretPlaceholder')}
                                                    />
                                                    <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.storedVaultBasicAuth', { provider: 'Cloudinary' })}
                                                </p>
                                            </div>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.username || !connectionParams.password || !connectionParams.options?.bucket,
                                            buttonColorClass: 'bg-indigo-600 hover:bg-indigo-700',
                                            connectionNameKey: getSuggestedConnectionName()
                                        })}
                                    </div>
                                ) : protocol === 'filelu' ? (
                                    /* FileLu Specific Form: API Key */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5">{t('ai.settings.apiKey')}</label>
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'filelu.com',
                                                            port: 443,
                                                            username: 'api-key'
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-violet-500 focus:border-violet-500"
                                                        placeholder={t('ai.settings.enterApiKey')}
                                                        autoFocus
                                                    />
                                                    <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                            </div>
                                            <p className="text-xs text-gray-400 mt-2 flex items-center gap-1.5">
                                                <span>{t('protocol.fileluTooltip')}</span>
                                                <a
                                                    href="https://filelu.com/5253515355.html"
                                                    target="_blank"
                                                    rel="noopener noreferrer"
                                                    className="text-sky-500 hover:text-sky-400 transition-colors"
                                                    title="FileLu"
                                                    aria-label={t('connection.forms.openProviderLink', { provider: 'FileLu' })}
                                                >
                                                    <ExternalLink size={12} />
                                                </a>
                                                <CopyLinkButton url="https://filelu.com/5253515355.html" size={12} />
                                            </p>
                                        </div>

                                        {renderRightColumn({
                                                disabled: !connectionParams.password,
                                                buttonColorClass: 'bg-sky-600 hover:bg-sky-700',
                                                connectionNameKey: getSuggestedConnectionName()
                                            })}
                                    </div>
                                ) : protocol === 'jottacloud' ? (
                                    /* Jottacloud Specific Form: Login Token only */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                <div className="flex items-center justify-between gap-2 mb-1.5">
                                                    <label className="block text-sm font-medium">{t('connection.jottacloudToken')}</label>
                                                    <span className="inline-flex items-center shrink-0">
                                                        <a
                                                            href="https://www.jottacloud.com/web/secure"
                                                            target="_blank"
                                                            rel="noopener noreferrer"
                                                            className="inline-flex items-center gap-1 text-xs text-amber-500 hover:text-amber-600 dark:text-amber-400 dark:hover:text-amber-300"
                                                        >
                                                            <KeyRound size={10} />
                                                            {t('connection.generatePersonalLoginToken')}
                                                        </a>
                                                        <CopyLinkButton url="https://www.jottacloud.com/web/secure" />
                                                    </span>
                                                </div>
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'jfs.jottacloud.com',
                                                            port: 443,
                                                            username: 'token'
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-purple-500 focus:border-purple-500"
                                                        placeholder={t('connection.jottacloudTokenPlaceholder')}
                                                        autoFocus
                                                    />
                                                    <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                            </div>
                                            <p className="text-xs text-gray-400 mt-2">
                                                {t('connection.jottacloudTokenHelp')}
                                            </p>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.password,
                                            buttonColorClass: 'bg-purple-600 hover:bg-purple-700'
                                        })}
                                    </div>
                                ) : protocol === 'dosya' ? (
                                    /* Dosya native API: the dos_ key, and the workspace when the key reaches several */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                {renderPasswordLabel(t('connection.forms.dosyaApiKey'))}
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'api.dosya.dev',
                                                            port: 443,
                                                            username: 'api-key',
                                                            providerId: connectionParams.providerId || 'dosya',
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-sky-500 focus:border-sky-500"
                                                        placeholder="dos_..."
                                                        autoFocus
                                                    />
                                                    <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.dosyaApiKeyHint')}
                                                </p>
                                            </div>
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5">{t('connection.forms.dosyaWorkspace')}</label>
                                                <input
                                                    type="text"
                                                    value={dosyaWorkspace(connectionParams.options) ?? ''}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        server: 'api.dosya.dev',
                                                        port: 443,
                                                        username: 'api-key',
                                                        providerId: connectionParams.providerId || 'dosya',
                                                        options: withDosyaWorkspace(connectionParams.options, e.target.value),
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-sky-500 focus:border-sky-500"
                                                    placeholder={t('connection.forms.dosyaWorkspacePlaceholder')}
                                                />
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.dosyaWorkspaceHint')}
                                                </p>
                                            </div>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.password,
                                            buttonColorClass: 'bg-sky-600 hover:bg-sky-700'
                                        })}
                                    </div>
                                ) : protocol === 'drime' ? (
                                    /* Drime Cloud Specific Form: API Token only */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                {renderPasswordLabel(t('connection.drimeToken'))}
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            password: e.target.value,
                                                            server: 'app.drime.cloud',
                                                            port: 443,
                                                            username: 'api-token'
                                                        })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-green-500 focus:border-green-500"
                                                        placeholder={t('connection.drimeTokenPlaceholder')}
                                                        autoFocus
                                                    />
                                                    <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                            </div>
                                            <p className="text-xs text-gray-400 mt-2">
                                                {t('connection.drimeTokenHelp')}
                                            </p>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.password,
                                            buttonColorClass: 'bg-green-600 hover:bg-green-700'
                                        })}
                                    </div>
                                ) : protocol === 'koofr' ? (
                                    /* Koofr Specific Form: Email + App Password */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: Credentials */}
                                        <div className="space-y-4">
                                        <div>
                                            {renderUsernameLabel(t('connection.koofrEmail'))}
                                            <input
                                                type="email"
                                                value={connectionParams.username}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    username: e.target.value,
                                                    server: 'app.koofr.net',
                                                    port: 443,
                                                })}
                                                className={`w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border ${usernamePatternIssue ? 'border-amber-500' : 'border-gray-300 dark:border-gray-600'} rounded-lg text-sm focus:ring-2 focus:ring-green-500 focus:border-green-500`}
                                                placeholder={t('connection.koofrEmailPlaceholder')}
                                                aria-invalid={!!usernamePatternIssue}
                                                autoFocus
                                            />
                                            {usernamePatternIssue && (
                                                <p className="mt-1.5 text-xs text-amber-600 dark:text-amber-400" role="alert">{t(usernamePatternIssue)}</p>
                                            )}
                                        </div>
                                        <div>
                                            {renderPasswordLabel(t('connection.koofrAppPassword'))}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        password: e.target.value,
                                                        server: 'app.koofr.net',
                                                        port: 443,
                                                    })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-green-500 focus:border-green-500"
                                                    placeholder={t('connection.koofrAppPasswordPlaceholder')}
                                                />
                                                <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>
                                        <p className="text-xs text-gray-400 mt-2">
                                            {t('connection.koofrHelp')}
                                        </p>
                                        </div>

                                        {renderRightColumn({ disabled: !connectionParams.username || !connectionParams.password, buttonColorClass: 'bg-green-600 hover:bg-green-700' })}
                                    </div>
                                ) : protocol === 'opendrive' ? (
                                    /* OpenDrive Specific Form - Username + Password */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: Credentials */}
                                        <div className="space-y-4">
                                        <div>
                                            {renderUsernameLabel(t('connection.emailAccount'))}
                                            <input
                                                type="text"
                                                value={connectionParams.username}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    username: e.target.value,
                                                    server: 'dev.opendrive.com',
                                                    port: 443,
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-cyan-500 focus:border-cyan-500"
                                                placeholder="email@example.com"
                                                autoFocus
                                            />
                                        </div>
                                        <div>
                                            {renderPasswordLabel(t('settings.password'))}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        password: e.target.value,
                                                        server: 'dev.opendrive.com',
                                                        port: 443,
                                                    })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-cyan-500 focus:border-cyan-500"
                                                    placeholder={t('settings.passwordPlaceholder')}
                                                />
                                                <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>
                                        <p className="text-xs text-gray-400 mt-2">{t('protocol.opendriveAuthHelp')} {t('protocol.opendriveNotApiKey')}</p>
                                        </div>

                                        {renderRightColumn({ disabled: !connectionParams.username || !connectionParams.password, buttonColorClass: 'bg-cyan-600 hover:bg-cyan-700' })}
                                    </div>
                                ) : protocol === 'github' ? (
                                    /* GitHub Specific Form: Owner/Repo + PAT */
                                    <div className="space-y-4 pt-2">
                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('github.ownerRepo')}</label>
                                            <input
                                                type="text"
                                                value={connectionParams.server}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    server: e.target.value,
                                                    port: 443,
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-gray-500 focus:border-gray-500"
                                                placeholder={t('protocol.githubOwnerRepoPlaceholder')}
                                                autoFocus
                                            />
                                        </div>
                                        <div className="flex gap-2 p-2.5 rounded-lg bg-blue-500/10 border border-blue-500/20 mt-1">
                                            <Info size={14} className="text-blue-400 flex-shrink-0 mt-0.5" />
                                            <p className="text-xs text-blue-300/80">{t('github.branchProtectionInfo')}</p>
                                        </div>
                                        {/* GitHub Auth Mode Selector */}
                                        <div className="space-y-2 mt-1">
                                            <label className="block text-xs font-medium text-gray-500 uppercase tracking-wide">{t('github.authMethod')}</label>

                                            {/* Mode buttons. Issue #215: switching auth method on a
                                                saved GitHub profile is allowed in edit. The handler
                                                clears the password so the operator supplies the new
                                                method's credential (PAT / App .pem / device-flow
                                                token) before saving; the active button stays
                                                non-clickable. */}
                                            <div className="flex gap-1.5">
                                                {(['authorize', 'pat', 'app'] as const).map((mode) => {
                                                    const isActive = connectionParams.options?.githubAuthMode === mode;
                                                    return (
                                                    <button
                                                        key={mode}
                                                        type="button"
                                                        disabled={isActive}
                                                        onClick={() => {
                                                            if (isActive) return;
                                                            onConnectionParamsChange({
                                                                ...connectionParams,
                                                                password: '',
                                                                options: { ...connectionParams.options, githubAuthMode: mode },
                                                            });
                                                        }}
                                                        className={`flex-1 px-2.5 py-2 text-xs font-medium rounded-lg border transition-colors ${
                                                            isActive
                                                                ? 'border-[var(--color-accent)] bg-[var(--color-accent)]/10 text-[var(--color-accent)]'
                                                                : 'border-gray-600 text-gray-400 hover:border-gray-400'
                                                        }`}
                                                    >
                                                        {mode === 'authorize' && t('github.modeAuthorize')}
                                                        {mode === 'pat' && t('github.modePat')}
                                                        {mode === 'app' && t('github.modeApp')}
                                                    </button>
                                                    );
                                                })}
                                            </div>

                                            {/* Mode: Authorize with GitHub (Device Flow) */}
                                            {connectionParams.options?.githubAuthMode === 'authorize' && (
                                                <div className="pt-1">
                                                    {/* Show "already authorized" if token exists in vault */}
                                                    {(connectionParams.password || hasVaultToken) && !gitHubDeviceFlow && (
                                                        <p className="text-xs text-green-500 text-center flex items-center justify-center gap-1 mb-2">
                                                            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3"><polyline points="20 6 9 17 4 12"/></svg>
                                                            {t('github.alreadyAuthorized')}
                                                        </p>
                                                    )}
                                                    <button
                                                        type="button"
                                                        onClick={async () => {
                                                            try {
                                                                const result = await invoke('github_device_flow_start') as { user_code: string; verification_uri: string; device_code: string; interval: number };
                                                                setGitHubDeviceFlow({
                                                                    userCode: result.user_code,
                                                                    verificationUri: result.verification_uri,
                                                                    deviceCode: result.device_code,
                                                                    interval: result.interval,
                                                                });
                                                            } catch (err) {
                                                                console.error('Device Flow failed:', err);
                                                                setGitHubAlert({
                                                                    title: t('github.authTitle'),
                                                                    message: t('github.authorizationFailed', { error: String(err) }),
                                                                    type: 'error',
                                                                });
                                                            }
                                                        }}
                                                        className="w-full flex items-center justify-center gap-2 px-4 py-3 text-sm font-medium rounded-lg border border-gray-600 hover:border-gray-400 hover:bg-gray-700 transition-colors"
                                                    >
                                                        <svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor"><path d="M12 0c-6.626 0-12 5.373-12 12 0 5.302 3.438 9.8 8.207 11.387.599.111.793-.261.793-.577v-2.234c-3.338.726-4.033-1.416-4.033-1.416-.546-1.387-1.333-1.756-1.333-1.756-1.089-.745.083-.729.083-.729 1.205.084 1.839 1.237 1.839 1.237 1.07 1.834 2.807 1.304 3.492.997.107-.775.418-1.305.762-1.604-2.665-.305-5.467-1.334-5.467-5.931 0-1.311.469-2.381 1.236-3.221-.124-.303-.535-1.524.117-3.176 0 0 1.008-.322 3.301 1.23.957-.266 1.983-.399 3.003-.404 1.02.005 2.047.138 3.006.404 2.291-1.552 3.297-1.23 3.297-1.23.653 1.653.242 2.874.118 3.176.77.84 1.235 1.911 1.235 3.221 0 4.609-2.807 5.624-5.479 5.921.43.372.823 1.102.823 2.222v3.293c0 .319.192.694.801.576 4.765-1.589 8.199-6.086 8.199-11.386 0-6.627-5.373-12-12-12z"/></svg>
                                                        {t('github.authorizeWithGitHub')}
                                                    </button>
                                                    <p className="text-xs text-gray-500 mt-1.5 text-center">{t('github.authorizeBrowserHint')}</p>
                                                </div>
                                            )}

                                            {/* Mode: Personal Access Token */}
                                            {connectionParams.options?.githubAuthMode === 'pat' && (
                                                <div className="pt-1">
                                                    <div className="relative">
                                                        <input
                                                            type={showPassword ? 'text' : 'password'}
                                                            data-clipboard-secret="true"
                                                            value={connectionParams.password}
                                                            onChange={(e) => onConnectionParamsChange({
                                                                ...connectionParams,
                                                                password: e.target.value,
                                                                port: 443,
                                                            })}
                                                            className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-gray-500 focus:border-gray-500"
                                                            placeholder="github_pat_xxxxxxxxxxxx"
                                                        />
                                                        <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                            {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                        </button>
                                                    </div>
                                                    <p className="text-xs text-gray-400 mt-1.5">
                                                        {t('connection.forms.githubPatHint')}{' '}
                                                        <a href="https://github.com/settings/personal-access-tokens/new" target="_blank" rel="noopener noreferrer" className="text-[var(--color-accent)] hover:underline">
                                                            {t('connection.forms.generateToken')}
                                                        </a>
                                                        <CopyLinkButton url="https://github.com/settings/personal-access-tokens/new" />
                                                    </p>
                                                </div>
                                            )}

                                            {/* Mode: App Installation (Bot mode with .pem) */}
                                            {connectionParams.options?.githubAuthMode === 'app' && (
                                                <div className="pt-1 space-y-2">
                                                    <p className="text-xs text-gray-400">{t('github.appModeHint')}</p>
                                                    <p className="text-xs text-gray-500">{t('github.appTokenDuration')}</p>
                                                    <div className="relative">
                                                        <input
                                                            type="text"
                                                            value={connectionParams.options?.githubAppId || ''}
                                                            onChange={(e) => onConnectionParamsChange({
                                                                ...connectionParams,
                                                                options: { ...connectionParams.options, githubAppId: e.target.value },
                                                            })}
                                                            disabled={gitHubAppFieldsLocked}
                                                            className={`w-full px-3 py-2 text-sm border rounded-lg ${gitHubAppFieldsLocked ? 'bg-gray-100 dark:bg-gray-800 text-gray-500 dark:text-gray-400 border-gray-200 dark:border-gray-700' : 'bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600'}`}
                                                            placeholder={t('github.appIdPlaceholder')}
                                                        />
                                                        {gitHubAppFieldsLocked && (
                                                            <button type="button" onClick={() => setGitHubAppFieldsLocked(false)} className="absolute right-2 top-1/2 -translate-y-1/2 text-xs text-[var(--color-accent)] hover:underline">
                                                                {t('common.edit')}
                                                            </button>
                                                        )}
                                                    </div>
                                                    <div className="relative">
                                                        <input
                                                            type="text"
                                                            value={connectionParams.options?.githubInstallationId || ''}
                                                            onChange={(e) => onConnectionParamsChange({
                                                                ...connectionParams,
                                                            options: { ...connectionParams.options, githubInstallationId: e.target.value },
                                                        })}
                                                        disabled={gitHubAppFieldsLocked}
                                                        className={`w-full px-3 py-2 text-sm border rounded-lg ${gitHubAppFieldsLocked ? 'bg-gray-100 dark:bg-gray-800 text-gray-500 dark:text-gray-400 border-gray-200 dark:border-gray-700' : 'bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600'}`}
                                                        placeholder={t('github.installationIdPlaceholder')}
                                                        />
                                                    </div>
                                                    <button
                                                        type="button"
                                                        onClick={async () => {
                                                            try {
                                                                const selected = await pickFile({
                                                                    title: t('github.selectPemTitle'),
                                                                    filters: [{ name: t('github.pemKeyLabel'), extensions: ['pem'] }],
                                                                    multiple: false,
                                                                });
                                                                if (selected) {
                                                                    const appId = connectionParams.options?.githubAppId || '';
                                                                    const installId = connectionParams.options?.githubInstallationId || '';
                                                                    if (!appId || !installId) {
                                                                        setGitHubAlert({
                                                                            title: t('github.appTitle'),
                                                                            message: t('github.appMissingIds'),
                                                                            type: 'warning',
                                                                        });
                                                                        return;
                                                                    }
                                                                    setGitHubPemLoading(true);
                                                                    // PEM read securely in backend: only path crosses IPC
                                                                    // SEC-GH-001: Token held backend-side, never returned via IPC
                                                                    const result = await invoke('github_app_token_from_pem', {
                                                                        pemPath: selected as string,
                                                                        appId,
                                                                        installationId: installId,
                                                                    }) as { success: boolean; expires_at: string };
                                                                    onConnectionParamsChange({
                                                                        ...connectionParams,
                                                                        password: '',
                                                                        options: {
                                                                            ...connectionParams.options,
                                                                            githubPemPath: selected as string,
                                                                            githubPemStored: true,
                                                                            githubTokenExpiresAt: result.expires_at,
                                                                        },
                                                                    });
                                                                    setGitHubAlert({
                                                                        title: t('github.appTitle'),
                                                                        message: t('github.pemStoredInVault'),
                                                                        type: 'warning',
                                                                    });
                                                                }
                                                            } catch (err) {
                                                                console.error('PEM auth failed:', err);
                                                                const errStr = String(err);
                                                                let message: string;
                                                                if (errStr.includes('not found') || errStr.includes('No such file')) {
                                                                    message = t('github.pemNotFound');
                                                                } else if (errStr.includes('Invalid PEM') || errStr.includes('InvalidKeyFormat') || errStr.includes('does not contain')) {
                                                                    message = t('github.pemInvalidFormat');
                                                                } else if (errStr.includes('empty')) {
                                                                    message = t('github.pemEmpty');
                                                                } else {
                                                                    message = t('github.operationFailed', { error: errStr });
                                                                }
                                                                setGitHubAlert({
                                                                    title: t('github.appTitle'),
                                                                    message,
                                                                    type: 'error',
                                                                });
                                                            } finally {
                                                                setGitHubPemLoading(false);
                                                            }
                                                        }}
                                                        className="w-full flex items-center justify-center gap-2 px-4 py-2.5 text-sm font-medium rounded-lg border border-gray-600 hover:border-gray-400 hover:bg-gray-700 transition-colors"
                                                    >
                                                        {gitHubPemLoading ? <Loader2 size={14} className="animate-spin" /> : <KeyRound size={14} />}
                                                        {gitHubPemLoading ? t('github.appTokenGenerating') : t('github.appImportPem')}
                                                    </button>
                                                    {gitHubPemInVault && !connectionParams.password && (
                                                        <p className="text-xs text-green-500 text-center flex items-center justify-center gap-1">
                                                            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"><rect x="3" y="11" width="18" height="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>
                                                            {t('github.pemVaultReady') || 'PEM key found in vault: ready to connect'}
                                                        </p>
                                                    )}
                                                    {connectionParams.password && (() => {
                                                        const expiresAt = connectionParams.options?.githubTokenExpiresAt;
                                                        const expiresMs = expiresAt ? Date.parse(expiresAt) : NaN;
                                                        const isExpired = Number.isFinite(expiresMs) && expiresMs <= Date.now();
                                                        const isExpiringSoon = Number.isFinite(expiresMs) && !isExpired && expiresMs <= Date.now() + 5 * 60 * 1000;
                                                        if (isExpired) {
                                                            return (
                                                                <p className="text-xs text-amber-500 text-center flex items-center justify-center gap-1">
                                                                    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3"><circle cx="12" cy="12" r="10"/><line x1="12" y1="8" x2="12" y2="12"/><line x1="12" y1="16" x2="12.01" y2="16"/></svg>
                                                                    {t('github.appTokenExpired')}
                                                                </p>
                                                            );
                                                        }
                                                        if (isExpiringSoon) {
                                                            return (
                                                                <p className="text-xs text-amber-400 text-center flex items-center justify-center gap-1">
                                                                    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>
                                                                    {t('github.appTokenExpiringSoon')}
                                                                </p>
                                                            );
                                                        }
                                                        const expiresDate = Number.isFinite(expiresMs) ? new Date(expiresMs).toLocaleTimeString() : '';
                                                        return (
                                                            <p className="text-xs text-green-500 text-center flex items-center justify-center gap-1">
                                                                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3"><polyline points="20 6 9 17 4 12"/></svg>
                                                                {expiresDate ? t('github.appTokenReady', { expiresAt: expiresDate }) : t('github.appTokenReadyShort')}
                                                            </p>
                                                        );
                                                    })()}
                                                    {connectionParams.options?.githubPemStored && (
                                                        <p className="text-xs text-blue-400 text-center flex items-center justify-center gap-1">
                                                            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"><rect x="3" y="11" width="18" height="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>
                                                            {t('github.pemVaultBadge')}
                                                        </p>
                                                    )}
                                                    <p className="text-xs text-gray-500">
                                                        <a href="https://github.com/settings/apps" target="_blank" rel="noopener noreferrer" className="text-[var(--color-accent)] hover:underline">
                                                            {t('github.manageApps')}
                                                        </a>
                                                        <CopyLinkButton url="https://github.com/settings/apps" />
                                                    </p>
                                                </div>
                                            )}
                                        </div>

                                        <div className="pt-2">
                                            <label className="block text-xs font-medium text-gray-500 uppercase tracking-wide mb-1.5">
                                                {t('connection.optionalSettings')}
                                            </label>
                                            <div className="space-y-2">
                                                <input
                                                    type="text"
                                                    value={quickConnectDirs.remoteDir}
                                                    onChange={(e) => onQuickConnectDirsChange({ ...quickConnectDirs, remoteDir: e.target.value })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                                    placeholder={t('connection.initialRemotePath')}
                                                />
                                                <div className="flex gap-2">
                                                    <input
                                                        type="text"
                                                        value={quickConnectDirs.localDir}
                                                        onChange={(e) => onQuickConnectDirsChange({ ...quickConnectDirs, localDir: e.target.value })}
                                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                                        placeholder={t('connection.initialLocalPath')}
                                                    />
                                                    <button
                                                        type="button"
                                                        onClick={handleBrowseLocalDir}
                                                        className="px-3 py-2 bg-gray-100 dark:bg-gray-700 hover:bg-gray-200 dark:hover:bg-gray-600 rounded-lg transition-colors"
                                                        title={t('common.browse')}
                                                    >
                                                        <FolderOpen size={16} />
                                                    </button>
                                                </div>
                                            </div>
                                        </div>

                                        <div className="pt-3 border-t border-gray-100 dark:border-gray-700/50">
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5 flex items-center gap-1.5">
                                                    <Save size={14} />
                                                    {t('connection.profileName')}
                                                </label>
                                                <input
                                                    type="text"
                                                    value={connectionName}
                                                    onChange={(e) => setConnectionName(e.target.value)}
                                                    placeholder={t('connection.profileName')}
                                                    className="w-full px-4 py-2.5 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-gray-500 focus:border-transparent"
                                                />
                                                {renderIconPicker()}
                                            </div>
                                        </div>

                                        <div className="pt-3">
                                            <button
                                                data-form-save={savesProfile ? true : undefined}
                                                onClick={handleConnectAndSave}
                                                disabled={loading || !connectionParams.server || (!connectionParams.password && !gitHubPemInVault && connectionParams.options?.githubAuthMode !== 'authorize')}
                                                className={`w-full py-3.5 rounded-lg font-medium text-white cursor-pointer shadow-[0_1px_3px_rgba(0,0,0,0.08)] dark:shadow-[0_1px_3px_rgba(0,0,0,0.3)] active:scale-[0.98] transition-all flex items-center justify-center gap-2
                                                ${loading ? 'bg-gray-400 cursor-not-allowed' : 'bg-gray-600 hover:bg-gray-700'}`}
                                            >
                                                {loading ? (
                                                    <><div className="w-5 h-5 border-2 border-white/30 border-t-white rounded-full animate-spin" /> {t('connection.connecting')}</>
                                                ) : (
                                                    <>{ConnectIcon} {editingProfileId || saveConnection ? t('common.save') : t('connection.connect')}</>
                                                )}
                                            </button>
                                        </div>
                                    </div>
                                ) : protocol === 'kdrive' ? (
                                    /* kDrive Specific Form: Drive ID + API Token (#369) */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: the secret comes first because drive
                                            discovery is authenticated by that token (#369). */}
                                        <div className="space-y-4">
                                        <div>
                                            <div className="flex items-center justify-between gap-2 mb-1.5">
                                                <label className="block text-sm font-medium">{t('connection.kdriveToken')}</label>
                                                <span className="inline-flex items-center shrink-0">
                                                    <a
                                                        href="https://manager.infomaniak.com/v3/ng/profile/user/token/list"
                                                        target="_blank"
                                                        rel="noopener noreferrer"
                                                        className="inline-flex items-center gap-1 text-xs text-amber-500 hover:text-amber-600 dark:text-amber-400 dark:hover:text-amber-300"
                                                    >
                                                        <ExternalLink size={10} />
                                                        {t('connection.kdriveCreateToken')}
                                                    </a>
                                                    <CopyLinkButton url="https://manager.infomaniak.com/v3/ng/profile/user/token/list" />
                                                </span>
                                            </div>
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        password: e.target.value,
                                                        server: 'api.infomaniak.com',
                                                        port: 443,
                                                        username: 'api-token'
                                                    })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-blue-500 focus:border-blue-500"
                                                    placeholder={t('connection.kdriveTokenPlaceholder')}
                                                />
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                            {/* Said here, before the token is pasted: a drive-only
                                                token connects fine and only Fetch is refused, with a
                                                403 naming the scope (#650). The hint has to sit where
                                                the token is created, not in the error. */}
                                            <p className="mt-1.5 text-xs text-gray-500 dark:text-gray-400">{t('connection.kdriveTokenScopes')}</p>
                                        </div>
                                        <DiscoverableTargetField
                                            label={t('connection.kdriveDriveId')}
                                            value={connectionParams.options?.drive_id || connectionParams.options?.bucket || ''}
                                            onChange={(rawValue) => {
                                                const value = rawValue.replace(/\D/g, '');
                                                onConnectionParamsChange({
                                                    ...connectionParams,
                                                    server: 'api.infomaniak.com',
                                                    port: 443,
                                                    username: 'api-token',
                                                    options: { ...connectionParams.options, bucket: value, drive_id: value },
                                                });
                                            }}
                                            onDiscover={() => discoverConnectionTargets('kdrive')}
                                            canDiscover={!!connectionParams.password}
                                            resetKey={discoveryRequestResetKey('kdrive', connectionParams, discoveryEditContext())}
                                            placeholder="1234567"
                                            inputMode="numeric"
                                            maxLength={10}
                                            helpText={t('connection.kdriveFindDriveIdHint')}
                                            required
                                        />
                                        </div>

                                        {renderRightColumn({ disabled: !connectionParams.password || !connectionParams.options?.bucket, buttonColorClass: 'bg-blue-600 hover:bg-blue-700' })}
                                    </div>
                                ) : protocol === 'proton' && protonNativeForm ? (
                                    /* Proton Drive, native client: browser sign-in through
                                       Proton's session fork. The session goes to the vault,
                                       never into this form; the account email comes back. */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                        <div className="rounded-lg border border-purple-200 dark:border-purple-800/60 bg-purple-50/60 dark:bg-purple-900/10 p-3 text-xs text-gray-600 dark:text-gray-300 space-y-2">
                                            <p className="text-sm font-medium text-gray-800 dark:text-gray-100">{t('connection.protonNativeTitle')}</p>
                                            <p>{t('connection.protonNativeBody')}</p>
                                            <p className="text-amber-700 dark:text-amber-400">{t('connection.protonNativeDisclosure')}</p>
                                        </div>
                                        {!protonNativeAvailable ? (
                                            <p className="text-sm text-red-600 dark:text-red-400">{t('connection.protonNativeUnavailable')}</p>
                                        ) : (
                                            <>
                                                <div className="flex items-center gap-3 flex-wrap">
                                                    <button
                                                        type="button"
                                                        disabled={protonSigningIn}
                                                        onClick={() => void protonSignIn()}
                                                        className="px-4 py-2.5 rounded-lg text-sm font-medium text-white bg-purple-600 hover:bg-purple-700 disabled:bg-gray-400 disabled:cursor-not-allowed flex items-center gap-2"
                                                    >
                                                        {protonSigningIn && <div className="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />}
                                                        {protonSignedIn ? t('connection.protonSignInAgain') : t('connection.protonSignIn')}
                                                    </button>
                                                    {protonSigningIn && (
                                                        <button
                                                            type="button"
                                                            onClick={cancelProtonSignIn}
                                                            className="text-sm text-gray-500 hover:text-gray-700 dark:hover:text-gray-300"
                                                        >
                                                            {t('common.cancel')}
                                                        </button>
                                                    )}
                                                    {!protonSigningIn && protonSignedIn && (
                                                        <span className="text-sm text-green-600 dark:text-green-400 flex items-center gap-1 break-all">
                                                            <Check size={14} /> {t('connection.protonSignedInAs', { email: connectionParams.username || 'Proton' })}
                                                        </span>
                                                    )}
                                                </div>
                                                {protonSigningIn && (
                                                    <p className="text-xs text-gray-500 dark:text-gray-400">{t('connection.protonWaitingBrowser')}</p>
                                                )}
                                                {protonSignInError && (
                                                    <p className="text-xs text-red-600 dark:text-red-400 break-words">{protonSignInError}</p>
                                                )}
                                                <p className="text-xs text-gray-400/70">{t('connection.protonSignInHelp')}</p>
                                                {!protonSigningIn && protonSignedIn && (
                                                    <button
                                                        type="button"
                                                        title={t('connection.protonSignOutHelp')}
                                                        onClick={() => void protonSignOut()}
                                                        className="text-xs text-gray-500 hover:text-red-600 dark:hover:text-red-400 underline"
                                                    >
                                                        {t('connection.protonSignOut')}
                                                    </button>
                                                )}
                                            </>
                                        )}
                                        </div>
                                        {renderRightColumn({
                                            disabled: loading || !protonNativeAvailable || !protonSignedIn || protonSigningIn,
                                            buttonColorClass: 'bg-purple-600 hover:bg-purple-700',
                                            connectionNameKey: 'Proton Drive',
                                            showCancelSaveAsNew: true,
                                        })}
                                    </div>
                                ) : protocol === 'proton' ? (
                                    /* Proton Drive: same two-column layout as MEGA / Filen.
                                       The setup box collapses once the status banner above
                                       reports the CLI installed and signed in. */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: setup */}
                                        <div className="space-y-3">
                                            <CollapsibleSetupBox
                                                key="setup-proton-cli"
                                                title={t('connection.protonCliTitle')}
                                                tone="amber"
                                                bridgeState={bridgeUiState}
                                                isBridge={isBridgeMode}
                                            >
                                                <p>{t('connection.protonCliBody')}</p>
                                                <p className="mt-2">{t('connection.protonConnectHint')}</p>
                                            </CollapsibleSetupBox>
                                        </div>
                                        {/* RIGHT COLUMN */}
                                        {renderRightColumn({
                                            disabled: loading || bridgeSaveBlocked,
                                            buttonColorClass: 'bg-purple-600 hover:bg-purple-700',
                                            connectionNameKey: 'Proton Drive',
                                            showCancelSaveAsNew: true,
                                        })}
                                    </div>
                                ) : protocol === 'internxt' ? (
                                    /* Internxt Specific Form */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: Credentials */}
                                        <div className="space-y-4">
                                        <div>
                                            {renderUsernameLabel(t('connection.emailAccount'))}
                                            <input
                                                type="email"
                                                value={connectionParams.username}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    username: e.target.value,
                                                    server: 'gateway.internxt.com',
                                                    port: 443
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-blue-500 focus:border-blue-500"
                                                placeholder={t('connection.internxtEmailPlaceholder')}
                                                autoFocus
                                            />
                                        </div>
                                        <div>
                                            {renderPasswordLabel()}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({ ...connectionParams, password: e.target.value })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-blue-500 focus:border-blue-500"
                                                    placeholder={t('connection.internxtPasswordPlaceholder')}
                                                />
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('connection.twoFactorCode')}</label>
                                            <TotpCodeInput
                                                value={connectionParams.options?.two_factor_code || ''}
                                                onChange={handleTotpCodeChange}
                                                autoFocus
                                            />
                                        </div>

                                        <div className="bg-blue-50 dark:bg-blue-900/10 p-3 rounded-lg border border-blue-100 dark:border-blue-900/30 text-xs text-blue-800 dark:text-blue-200">
                                            <p className="font-medium mb-1">{t('connection.internxtEncryptionTitle')}</p>
                                            <p className="opacity-80">
                                                {t('connection.internxtEncryptionDesc')}
                                            </p>
                                        </div>
                                        </div>

                                        {renderRightColumn({ disabled: !connectionParams.username || !connectionParams.password, buttonColorClass: 'bg-blue-600 hover:bg-blue-700', showE2ENote: 'connection.endToEndAes' })}
                                    </div>
                                ) : protocol === 'filen' ? (
                                    /* Filen Specific Form */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: Credentials */}
                                        <div className="space-y-4">
                                        <div>
                                            {renderUsernameLabel(t('connection.emailAccount'))}
                                            <input
                                                type="email"
                                                value={connectionParams.username}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    username: e.target.value,
                                                    server: 'filen.io',
                                                    port: 443
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-emerald-500 focus:border-emerald-500"
                                                placeholder={t('settings.filenEmailPlaceholder')}
                                                autoFocus
                                            />
                                        </div>
                                        <div>
                                            {renderPasswordLabel()}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({ ...connectionParams, password: e.target.value })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-emerald-500 focus:border-emerald-500"
                                                    placeholder={t('connection.filenPasswordPlaceholder')}
                                                />
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('connection.twoFactorCode')}</label>
                                            <TotpCodeInput
                                                value={connectionParams.options?.two_factor_code || ''}
                                                onChange={handleTotpCodeChange}
                                                autoFocus
                                            />
                                        </div>

                                        <StoredTotpSecretDisclosure
                                            value={connectionParams.options?.totp_secret || ''}
                                            onChange={(value) => onConnectionParamsChange({
                                                ...connectionParams,
                                                options: { ...connectionParams.options, totp_secret: value || undefined }
                                            })}
                                            accent="emerald"
                                        />

                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('connection.filenApiKey')}</label>
                                            <div className="relative">
                                                <input
                                                    type={showFilenApiKey ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.options?.filen_api_key || ''}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        options: { ...connectionParams.options, filen_api_key: e.target.value || undefined }
                                                    })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono focus:ring-2 focus:ring-emerald-500 focus:border-emerald-500"
                                                    placeholder={t('connection.filenApiKeyPlaceholder')}
                                                    autoComplete="off"
                                                    spellCheck={false}
                                                />
                                                <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowFilenApiKey(!showFilenApiKey)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showFilenApiKey ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                            <p className="mt-1.5 text-xs text-gray-500 dark:text-gray-400">{t('connection.filenApiKeyHelp')}</p>
                                        </div>

                                        <div className="bg-emerald-50 dark:bg-emerald-900/10 p-3 rounded-lg border border-emerald-100 dark:border-emerald-900/30 text-xs text-emerald-800 dark:text-emerald-200">
                                            <p className="font-medium mb-1">{t('connection.filenEncryptionTitle')}</p>
                                            <p className="opacity-80">
                                                {t('connection.filenEncryptionDesc')}
                                            </p>
                                        </div>
                                        </div>

                                        {renderRightColumn({ disabled: !connectionParams.username || !connectionParams.password, buttonColorClass: 'bg-emerald-600 hover:bg-emerald-700', showE2ENote: 'connection.endToEndAes' })}
                                    </div>
                                ) : protocol === 'backblaze' ? (
                                    /* Backblaze B2 native form */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <div>
                                                {renderUsernameLabel(t('connection.forms.applicationKeyId'))}
                                                <input
                                                    type="text"
                                                    value={connectionParams.username}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        username: e.target.value,
                                                        server: 'api.backblazeb2.com',
                                                        port: 443,
                                                        providerId: connectionParams.providerId || selectedProviderId || 'backblaze-native',
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-red-500 focus:border-red-500"
                                                    placeholder="003d90ca9d33900000000001"
                                                    autoFocus
                                                />
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.backblazeKeyIdHint')}
                                                </p>
                                            </div>
                                            <div>
                                                {renderPasswordLabel(t('connection.forms.applicationKey'))}
                                                <div className="relative">
                                                    <input
                                                        type={showPassword ? 'text' : 'password'}
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.password}
                                                        onChange={(e) => onConnectionParamsChange({ ...connectionParams, password: e.target.value })}
                                                        className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-red-500 focus:border-red-500"
                                                    />
                                                    <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                        {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                    </button>
                                                </div>
                                                <p className="text-xs text-gray-500 mt-1">{t('connection.forms.backblazeKeyHint')}</p>
                                            </div>
                                            <DiscoverableTargetField
                                                label={t('protocol.bucketName')}
                                                value={connectionParams.options?.bucket || ''}
                                                onChange={(bucket) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    server: connectionParams.server || 'api.backblazeb2.com',
                                                    port: connectionParams.port || 443,
                                                    options: { ...(connectionParams.options || {}), bucket },
                                                })}
                                                onDiscover={() => discoverConnectionTargets('backblaze')}
                                                canDiscover={!!connectionParams.username && !!connectionParams.password}
                                                resetKey={discoveryRequestResetKey('backblaze', connectionParams, discoveryEditContext())}
                                                placeholder="my-b2-bucket"
                                                helpText={t('connection.forms.bucketNameExactHint')}
                                                required
                                            />

                                            <div className="bg-red-50 dark:bg-red-900/10 p-3 rounded-lg border border-red-100 dark:border-red-900/30 text-xs text-red-800 dark:text-red-200">
                                                <p className="font-medium mb-1 flex items-center gap-1.5">
                                                    <Info size={12} className="shrink-0" />
                                                    {t('connection.b2NativeAdvantagesTitle')}
                                                </p>
                                                <ul className="opacity-80 space-y-0.5 list-disc list-inside marker:text-red-400">
                                                    <li>{t('connection.b2NativeAdvLargeFiles')}</li>
                                                    <li>{t('connection.b2NativeAdvSoftDelete')}</li>
                                                    <li>{t('connection.b2NativeAdvBucketUsage')}</li>
                                                    <li>{t('connection.b2NativeAdvShareLinks')}</li>
                                                    <li>{t('connection.b2NativeAdvVersions')}</li>
                                                </ul>
                                            </div>
                                        </div>

                                        {renderRightColumn({
                                            disabled: !connectionParams.username || !connectionParams.password || !connectionParams.options?.bucket,
                                            buttonColorClass: 'bg-red-600 hover:bg-red-700',
                                            showCancelSaveAsNew: true,
                                        })}
                                    </div>
                                ) : protocol === 'twake' ? (
                                    /* Twake Drive: instance address + browser sign-in (OAuth2, dynamic client registration) */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('connection.twakeInstance')}</label>
                                            <input
                                                type="url"
                                                value={connectionParams.server}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    server: e.target.value,
                                                    port: 443,
                                                    // A sign-in belongs to one instance: a new address needs a new one.
                                                    password: '',
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-sky-500 focus:border-sky-500"
                                                placeholder="https://yourname.twake.app"
                                                autoFocus
                                            />
                                            <p className="text-xs text-gray-400 mt-1.5">{t('connection.twakeInstanceHelp')}</p>
                                        </div>
                                        <div className="flex items-center gap-3">
                                            <button
                                                type="button"
                                                disabled={!connectionParams.server || twakeSigningIn}
                                                onClick={async () => {
                                                    setTwakeSignInError(null);
                                                    setTwakeSigningIn(true);
                                                    const token = `twake_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
                                                    twakeSignInTokenRef.current = token;
                                                    try {
                                                        const result = await invoke<{ instance: string; credentials: string }>('twake_sign_in', {
                                                            params: {
                                                                instance: connectionParams.server,
                                                                connectToken: token,
                                                            },
                                                        });
                                                        onConnectionParamsChange({
                                                            ...connectionParams,
                                                            server: result.instance,
                                                            port: 443,
                                                            password: result.credentials,
                                                        });
                                                    } catch (err) {
                                                        setTwakeSignInError(String(err));
                                                    } finally {
                                                        twakeSignInTokenRef.current = null;
                                                        setTwakeSigningIn(false);
                                                    }
                                                }}
                                                className="px-4 py-2.5 rounded-lg text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 disabled:bg-gray-400 disabled:cursor-not-allowed flex items-center gap-2"
                                            >
                                                {twakeSigningIn && <div className="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />}
                                                {connectionParams.password?.startsWith('twake1:') ? t('connection.twakeSignInAgain') : t('connection.twakeSignIn')}
                                            </button>
                                            {twakeSigningIn && (
                                                <button
                                                    type="button"
                                                    onClick={() => {
                                                        const token = twakeSignInTokenRef.current;
                                                        if (token) invoke('cancel_connection', { token }).catch(() => { });
                                                    }}
                                                    className="text-sm text-gray-500 hover:text-gray-700 dark:hover:text-gray-300"
                                                >
                                                    {t('common.cancel')}
                                                </button>
                                            )}
                                            {!twakeSigningIn && connectionParams.password?.startsWith('twake1:') && (
                                                <span className="text-sm text-green-600 dark:text-green-400 flex items-center gap-1">
                                                    <Check size={14} /> {t('connection.twakeSignedIn')}
                                                </span>
                                            )}
                                        </div>
                                        {twakeSigningIn && (
                                            <p className="text-xs text-gray-500 dark:text-gray-400">{t('connection.twakeWaitingBrowser')}</p>
                                        )}
                                        {twakeSignInError && (
                                            <p className="text-xs text-red-600 dark:text-red-400 break-words">{twakeSignInError}</p>
                                        )}
                                        <p className="text-xs text-gray-400/70">{t('connection.twakeSignInHelp')}</p>
                                        </div>
                                        {renderRightColumn({ disabled: !connectionParams.server || !connectionParams.password?.startsWith('twake1:') || twakeSigningIn, buttonColorClass: 'bg-sky-600 hover:bg-sky-700' })}
                                    </div>
                                ) : protocol === 'immich' ? (
                                    /* Immich Specific Form: Server URL + API Key */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: Credentials */}
                                        <div className="space-y-4">
                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('connection.immichServerUrl')}</label>
                                            <input
                                                type="url"
                                                value={connectionParams.server}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    server: e.target.value,
                                                    port: 443,
                                                    username: 'api-key'
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500"
                                                placeholder={connectionParams.providerId === 'pixelunion' ? 'https://yourname.pixelunion.eu' : 'https://immich.example.com'}
                                                autoFocus
                                            />
                                        </div>
                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('ai.settings.apiKey')}</label>
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        password: e.target.value,
                                                        server: connectionParams.server || '',
                                                        port: 443,
                                                        username: 'api-key'
                                                    })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500"
                                                    placeholder={t('connection.immichApiKeyPlaceholder')}
                                                />
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>
                                        <p className="text-xs text-gray-400 mt-2">
                                            {t('connection.immichApiKeyHelp')}
                                        </p>
                                        <p className="text-xs text-gray-400/70 mt-1.5">
                                            {t('connection.immichOps')}
                                        </p>
                                        </div>

                                        {renderRightColumn({ disabled: !connectionParams.server || !connectionParams.password, buttonColorClass: 'bg-indigo-600 hover:bg-indigo-700' })}
                                    </div>
                                ) : protocol === 'mega' ? (
                                    /* MEGA Specific Form (Beta v0.5.0). #369: two-column
                                       layout like every other Quick Connect page. The wide
                                       card gives the MEGA MODES bar room (S4 no longer wraps),
                                       and the shared right column brings Wrappers/Overlays
                                       (Crypt), Remember credentials and Save to API/CMD, which
                                       the legacy single-column form never exposed. */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        {/* LEFT COLUMN: MEGA credentials + connection-backend selector */}
                                        <div className="space-y-4">
                                        <div>
                                            {renderUsernameLabel(t('connection.emailAccount'))}
                                            <input
                                                type="email"
                                                value={connectionParams.username}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    username: e.target.value,
                                                    server: 'mega.nz', // Force dummy server for internal logic
                                                    port: 443
                                                })}
                                                className={`w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border ${usernamePatternIssue ? 'border-amber-500' : 'border-gray-300 dark:border-gray-600'} rounded-lg text-sm focus:ring-2 focus:ring-red-500 focus:border-red-500`}
                                                placeholder={t('connection.megaEmailPlaceholder')}
                                                aria-invalid={!!usernamePatternIssue}
                                                autoFocus
                                            />
                                            {usernamePatternIssue && (
                                                <p className="mt-1.5 text-xs text-amber-600 dark:text-amber-400" role="alert">{t(usernamePatternIssue)}</p>
                                            )}
                                        </div>
                                        <div>
                                            {renderPasswordLabel()}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({ ...connectionParams, password: e.target.value })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-red-500 focus:border-red-500"
                                                    placeholder={t('connection.megaPasswordPlaceholder')}
                                                />
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>

                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('connection.twoFactorCode')}</label>
                                            <TotpCodeInput
                                                value={connectionParams.options?.two_factor_code || ''}
                                                onChange={handleTotpCodeChange}
                                                autoFocus
                                            />
                                        </div>

                                        <StoredTotpSecretDisclosure
                                            value={connectionParams.options?.totp_secret || ''}
                                            onChange={(value) => onConnectionParamsChange({
                                                ...connectionParams,
                                                options: { ...connectionParams.options, totp_secret: value || undefined }
                                            })}
                                            accent="red"
                                        />

                                        <div className="space-y-2">
                                            <label className="block text-xs font-medium text-gray-500 uppercase tracking-wide">
                                                {t('connection.megaConnectionMode')}
                                            </label>
                                            <div className="grid grid-cols-2 gap-2">
                                                {(['native', 'megacmd'] as const).map((mode) => {
                                                    const isActive = megaMode === mode;
                                                    // Issue #215 (Ehud): native <-> MEGAcmd is a sub-mode of
                                                    // the same MEGA account on the same `mega` protocol (only
                                                    // `options.mega_mode` differs), so it can be switched and
                                                    // saved in place even while editing a saved profile. The
                                                    // previous edit-lock left the non-active button greyed out,
                                                    // so an existing MEGAcmd profile could never switch to
                                                    // Native API (and vice versa).
                                                    return (
                                                        <button
                                                            key={mode}
                                                            type="button"
                                                            onClick={() => onConnectionParamsChange({
                                                                ...connectionParams,
                                                                options: {
                                                                    ...connectionParams.options,
                                                                    mega_mode: mode,
                                                                },
                                                            })}
                                                            className={`rounded-lg border px-3 py-3 text-left transition-colors ${
                                                                isActive
                                                                    ? 'border-red-500 bg-red-500/10 text-red-700 dark:text-red-300'
                                                                    : 'border-gray-300 bg-white text-gray-700 hover:border-red-300 dark:border-gray-600 dark:bg-gray-800 dark:text-gray-300 dark:hover:border-red-500/60'
                                                            }`}
                                                        >
                                                            <div className="text-sm font-medium">
                                                                {mode === 'native'
                                                                    ? t('connection.megaModeNative')
                                                                    : t('connection.megaModeCmd')}
                                                            </div>
                                                            <p className="mt-1 text-xs opacity-80">
                                                                {mode === 'native'
                                                                    ? t('connection.megaModeNativeDesc')
                                                                    : t('connection.megaModeCmdDesc')}
                                                            </p>
                                                        </button>
                                                    );
                                                })}
                                            </div>
                                        </div>

                                        <div className="bg-blue-50 dark:bg-blue-900/10 p-3 rounded-lg border border-blue-100 dark:border-blue-900/30 text-xs text-blue-800 dark:text-blue-200">
                                            <p className="font-medium mb-1">
                                                {isMegaCmdMode ? t('connection.megaRequirement') : t('connection.megaNativeNotice')}
                                            </p>
                                            <p className="opacity-80">
                                                {isMegaCmdMode ? t('connection.megaRequirementDesc') : t('connection.megaNativeNoticeDesc')}
                                                {isMegaCmdMode && (
                                                    <>
                                                    <a
                                                        href="https://mega.io/cmd"
                                                        target="_blank"
                                                        rel="noopener noreferrer"
                                                        className="block mt-1 underline hover:text-blue-600 dark:hover:text-blue-300"
                                                    >
                                                        {t('connection.downloadMegacmd')}
                                                    </a>
                                                    <CopyLinkButton url="https://mega.io/cmd" size={11} />
                                                    </>
                                                )}
                                            </p>
                                        </div>

                                        <div className="bg-red-50 dark:bg-red-900/10 p-3 rounded-lg border border-red-100 dark:border-red-900/30">
                                            <Checkbox
                                                checked={connectionParams.options?.save_session !== false}
                                                onChange={(v) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    options: { ...connectionParams.options, save_session: v }
                                                })}
                                                label={
                                                    <div>
                                                        <span className="text-sm font-medium text-gray-900 dark:text-gray-200">{t('connection.rememberSession')}</span>
                                                        <p className="text-xs text-gray-500 dark:text-gray-400 mt-0.5">
                                                            {t('connection.sessionKeysStored')}
                                                        </p>
                                                    </div>
                                                }
                                            />

                                            {isMegaCmdMode && (
                                                <div className="mt-3 pt-3 border-t border-red-200 dark:border-red-900/30">
                                                    <Checkbox
                                                        checked={!!connectionParams.options?.logout_on_disconnect}
                                                        onChange={(v) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            options: { ...connectionParams.options, logout_on_disconnect: v }
                                                        })}
                                                        label={
                                                            <div>
                                                                <span className="text-sm font-medium text-gray-900 dark:text-gray-200">{t('connection.logoutOnDisconnect')}</span>
                                                                <p className="text-xs text-gray-500 dark:text-gray-400 mt-0.5">
                                                                    {t('connection.logoutOnDisconnectDesc')}
                                                                </p>
                                                            </div>
                                                        }
                                                    />
                                                </div>
                                            )}
                                        </div>
                                        </div>
                                        {/* RIGHT COLUMN: shared block (profile name + icon,
                                            local/remote path, Wrappers/Overlays -> Crypt,
                                            Remember credentials, Save). #369: this is what
                                            brings the transparent Crypt overlay to MEGA
                                            API/CMD, which the legacy single-column form never
                                            exposed. Edit-mode Save stays blocked while a fresh
                                            one-time TOTP is typed (a code must never be
                                            persisted), matching the old custom footer. */}
                                        {renderRightColumn({
                                            disabled: !connectionParams.username || !connectionParams.password || (!!editingProfileId && !!connectionParams.options?.two_factor_code),
                                            buttonColorClass: 'bg-red-600 hover:bg-red-700',
                                            showCancelSaveAsNew: true,
                                            connectionNameKey: t('connection.megaConnectionNamePlaceholder'),
                                            remotePathPlaceholder: t('connection.initialRemotePathMega'),
                                            showE2ENote: 'connection.endToEndEncrypted',
                                        })}
                                    </div>
                                ) : protocol === 'gitlab' ? (
                                    /* GitLab Form: single-column like GitHub */
                                    <div className="space-y-4 pt-2">
                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('gitlab.projectPath')}</label>
                                            <input
                                                type="text"
                                                value={connectionParams.server}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    server: e.target.value,
                                                    port: 443,
                                                    options: gitlabOptionsForServer(connectionParams.options, e.target.value),
                                                })}
                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-orange-500 focus:border-orange-500"
                                                placeholder={t('gitlab.projectPathPlaceholder')}
                                                autoFocus
                                            />
                                            <p className="text-xs text-gray-400 mt-1.5">
                                                {t('gitlab.projectPathHint')}
                                            </p>
                                            {connectionParams.server.includes('/') && gitlabInstanceOf(connectionParams.server) && (
                                                <p className="text-xs text-gray-500 dark:text-gray-400 mt-1" data-testid="gitlab-token-destination">
                                                    {t('gitlab.tokenGoesTo', { instance: gitlabInstanceOf(connectionParams.server) ?? '' })}
                                                </p>
                                            )}
                                        </div>
                                        <div>
                                            <label className="block text-sm font-medium mb-1.5">{t('gitlab.accessToken')}</label>
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        password: e.target.value,
                                                        port: 443,
                                                    })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-orange-500 focus:border-orange-500"
                                                    placeholder="glpat-xxxxxxxxxxxx"
                                                />
                                                <button data-agent="deny" type="button" tabIndex={-1} onClick={() => setShowPassword(!showPassword)} className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                            <p className="text-xs text-gray-400 mt-1.5">
                                                {t('gitlab.tokenHint')}{' '}
                                                <a href="https://gitlab.com/-/user_settings/personal_access_tokens" target="_blank" rel="noopener noreferrer" className="underline hover:text-orange-400">{t('gitlab.createToken')}</a><CopyLinkButton url="https://gitlab.com/-/user_settings/personal_access_tokens" />
                                            </p>
                                        </div>

                                        {/* Optional: Branch + Remote/Local Path + Self-hosted TLS */}
                                        <div className="pt-2">
                                            <label className="block text-xs font-medium text-gray-500 uppercase tracking-wide mb-1.5">
                                                {t('connection.optionalSettings')}
                                            </label>
                                            <div className="space-y-2">
                                                <input
                                                    type="text"
                                                    value={connectionParams.options?.githubBranch || ''}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        options: { ...connectionParams.options, githubBranch: e.target.value },
                                                    })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                                    placeholder={t('gitlab.branchPlaceholder')}
                                                />
                                                <input
                                                    type="text"
                                                    value={quickConnectDirs.remoteDir}
                                                    onChange={(e) => onQuickConnectDirsChange({ ...quickConnectDirs, remoteDir: e.target.value })}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                                    placeholder={t('connection.initialRemotePath')}
                                                />
                                                <div className="flex gap-2">
                                                    <input
                                                        type="text"
                                                        value={quickConnectDirs.localDir}
                                                        onChange={(e) => onQuickConnectDirsChange({ ...quickConnectDirs, localDir: e.target.value })}
                                                        className="flex-1 px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                                        placeholder={t('connection.initialLocalPath')}
                                                    />
                                                    <button
                                                        type="button"
                                                        onClick={handleBrowseLocalDir}
                                                        className="px-3 py-2.5 bg-gray-100 dark:bg-gray-700 hover:bg-gray-200 dark:hover:bg-gray-600 rounded-lg transition-colors"
                                                        title={t('common.browse')}
                                                    >
                                                        <FolderOpen size={16} />
                                                    </button>
                                                </div>
                                                {/* Self-hosted TLS toggle: only show when host looks self-hosted */}
                                                {connectionParams.server && namesSelfHostedGitLab(connectionParams.server) && (
                                                    <label className="flex items-center gap-2 text-xs text-gray-500 dark:text-gray-400 cursor-pointer">
                                                        <input
                                                            type="checkbox"
                                                            checked={connectionParams.options?.verifyCert === false}
                                                            onChange={(e) => onConnectionParamsChange({
                                                                ...connectionParams,
                                                                options: { ...connectionParams.options, verifyCert: e.target.checked ? false : undefined },
                                                            })}
                                                            className="rounded border-gray-300 dark:border-gray-600"
                                                        />
                                                        {t('gitlab.acceptSelfSignedCerts')}
                                                    </label>
                                                )}
                                            </div>
                                        </div>

                                        {/* Save Connection */}
                                        <div className="pt-3 border-t border-gray-100 dark:border-gray-700/50">
                                            <div>
                                                <label className="block text-sm font-medium mb-1.5 flex items-center gap-1.5">
                                                    <Save size={14} />
                                                    {t('connection.profileName')}
                                                </label>
                                                <input
                                                    type="text"
                                                    value={connectionName}
                                                    onChange={(e) => setConnectionName(e.target.value)}
                                                    placeholder={t('connection.profileName')}
                                                    className="w-full px-4 py-2.5 bg-white dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-orange-500 focus:border-transparent"
                                                />
                                                {renderIconPicker()}
                                            </div>
                                        </div>

                                        {/* Connect Button */}
                                        <div className="pt-2">
                                            <button
                                                data-form-save={savesProfile ? true : undefined}
                                                onClick={handleConnectAndSave}
                                                disabled={loading || bridgeSaveBlocked || !connectionParams.server || !connectionParams.password}
                                                className={`w-full py-3.5 rounded-lg font-medium text-white cursor-pointer shadow-[0_1px_3px_rgba(0,0,0,0.08)] dark:shadow-[0_1px_3px_rgba(0,0,0,0.3)] active:scale-[0.98] transition-all flex items-center justify-center gap-2
                                                ${loading ? 'bg-gray-400 cursor-not-allowed' : 'bg-orange-600 hover:bg-orange-700'}`}
                                            >
                                                {loading ? (
                                                    <><div className="w-5 h-5 border-2 border-white/30 border-t-white rounded-full animate-spin" /> {t('connection.connecting')}</>
                                                ) : (
                                                    <>{ConnectIcon} {editingProfileId || saveConnection ? t('common.save') : t('connection.connect')}</>
                                                )}
                                            </button>
                                        </div>
                                    </div>
                                ) : protocol === 'swift' ? (
                                    /* Blomp / OpenStack Swift Form */
                                    <div className="grid grid-cols-1 md:grid-cols-2 gap-6 items-start">
                                    <div className="space-y-4">
                                        <div>
                                            {renderUsernameLabel(t('connection.emailAccount'))}
                                            <input
                                                type="email"
                                                value={connectionParams.username}
                                                onChange={(e) => onConnectionParamsChange({
                                                    ...connectionParams,
                                                    username: e.target.value,
                                                })}
                                                className={`w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border ${usernamePatternIssue ? 'border-amber-500' : 'border-gray-300 dark:border-gray-600'} rounded-lg text-sm focus:ring-2 focus:ring-purple-500 focus:border-purple-500`}
                                                placeholder="your@blomp.com"
                                                aria-invalid={!!usernamePatternIssue}
                                                autoFocus
                                            />
                                            {usernamePatternIssue && (
                                                <p className="mt-1.5 text-xs text-amber-600 dark:text-amber-400" role="alert">{t(usernamePatternIssue)}</p>
                                            )}
                                        </div>
                                        <div>
                                            {renderPasswordLabel()}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({ ...connectionParams, password: e.target.value })}
                                                    className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-purple-500 focus:border-purple-500"
                                                    placeholder={t('connection.password')}
                                                />
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                        </div>

                                        {/* Swift authentication endpoint and provider options */}
                                        <div className="pt-2">
                                            <button
                                                type="button"
                                                onClick={() => setShowAdvanced(!showAdvanced)}
                                                aria-expanded={showAdvanced}
                                                className="flex items-center gap-1.5 text-xs text-gray-400 hover:text-gray-500 dark:text-gray-500 dark:hover:text-gray-400 transition-colors"
                                            >
                                                <Settings size={12} />
                                                {t('connection.optionalSettings')}
                                                <ChevronDown size={12} className={`transition-transform duration-200 ${showAdvanced ? 'rotate-180' : ''}`} />
                                            </button>
                                            {showAdvanced && <div className="mt-2 space-y-2">
                                                {/* Swift is a protocol, not just Blomp. The auth URL is
                                                    editable so a private OpenStack can be reached, and the
                                                    preset identity follows it (see isBlompAuthUrl). */}
                                                <label className="block text-xs font-medium text-gray-500" htmlFor={swiftAuthUrlId}>
                                                    {t('connection.swiftAuthUrl')}
                                                </label>
                                                <input
                                                    id={swiftAuthUrlId}
                                                    type="text"
                                                    value={connectionParams.server}
                                                    disabled={!advancedUnlocked}
                                                    onChange={(e) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        server: e.target.value,
                                                        port: connectionParams.port || 443,
                                                        // Leaving Blomp drops its preset opt-in: a private
                                                        // OpenStack has to accept a cleartext object store
                                                        // for itself. Returning to Blomp restores it. Only
                                                        // the crossing decides, so editing the URL cannot
                                                        // untick a box the user ticked: see
                                                        // swiftOptionsForAuthUrl.
                                                        options: swiftOptionsForAuthUrl(
                                                            connectionParams.server,
                                                            e.target.value,
                                                            connectionParams.options,
                                                        ),
                                                    })}
                                                    className={`w-full px-3 py-2 border rounded-lg text-sm ${advancedUnlocked ? 'bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600' : 'bg-gray-100 dark:bg-gray-800 border-gray-200 dark:border-gray-700 text-gray-400 dark:text-gray-500 cursor-not-allowed'}`}
                                                    placeholder={t('connection.swiftAuthUrl')}
                                                />
                                                <ResetEndpointLink
                                                    provider={selectedProvider}
                                                    params={connectionParams}
                                                    fallbackPort={443}
                                                    // The Swift auth URL input stays empty while blank.
                                                    blankShowsDefault={false}
                                                    onReset={(def) => onConnectionParamsChange({
                                                        ...connectionParams,
                                                        server: def.server,
                                                        // A preset without its own port resets to the
                                                        // fallback, not to the custom one being edited.
                                                        port: def.port ?? 443,
                                                        // Resetting the auth URL crosses the Blomp
                                                        // boundary exactly like editing it, so the
                                                        // opt-in follows the preset again.
                                                        options: swiftOptionsForAuthUrl(
                                                            connectionParams.server,
                                                            def.server,
                                                            connectionParams.options,
                                                        ),
                                                    })}
                                                />
                                                {!advancedUnlocked && (
                                                    <button type="button" onClick={() => setShowAdvancedWarning(true)} className="inline-flex items-center gap-1 text-xs text-blue-500 hover:text-blue-600 dark:text-blue-400 dark:hover:text-blue-300">
                                                        <Pencil size={10} />{t('common.edit')}
                                                    </button>
                                                )}
                                                {showAdvancedWarning && (
                                                    <div className="p-3 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-700/50 rounded-lg">
                                                        <p className="text-xs text-amber-700 dark:text-amber-300 mb-2">
                                                            <Shield size={12} className="inline mr-1 -mt-0.5" />{t('protocol.advancedWarning')}
                                                        </p>
                                                        <div className="flex gap-2">
                                                            <button type="button" onClick={() => { setAdvancedUnlocked(true); setShowAdvancedWarning(false); }} className="px-3 py-1 text-xs bg-amber-500 hover:bg-amber-600 text-white rounded-md transition-colors">
                                                                {t('protocol.advancedUnlock')}
                                                            </button>
                                                            <button type="button" onClick={() => setShowAdvancedWarning(false)} className="px-3 py-1 text-xs text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-300">
                                                                {t('common.cancel')}
                                                            </button>
                                                        </div>
                                                    </div>
                                                )}
                                                {/* The consent for the sign-in, below, covers the files too. */}
                                                {!asksCleartextConsent(connectionParams) && !isBlompAuthUrl(connectionParams.server) && (
                                                    <label className="flex items-start gap-2 text-xs text-gray-500 dark:text-gray-400 cursor-pointer">
                                                        <input
                                                            type="checkbox"
                                                            checked={connectionParams.options?.allowCleartextStorage === true}
                                                            onChange={(e) => onConnectionParamsChange({
                                                                ...connectionParams,
                                                                options: {
                                                                    ...connectionParams.options,
                                                                    allowCleartextStorage: e.target.checked ? true : undefined,
                                                                },
                                                            })}
                                                            className="mt-0.5 rounded border-gray-300 dark:border-gray-600"
                                                        />
                                                        <span>{t('connection.swiftAllowCleartextStorage')}</span>
                                                    </label>
                                                )}
                                            </div>}
                                            {/* Outside the optional settings: without it the connect is refused. */}
                                            {asksCleartextConsent(connectionParams) && (
                                                <label className="mt-2 flex items-start gap-2 text-xs text-amber-600 dark:text-amber-400 cursor-pointer">
                                                    <input
                                                        type="checkbox"
                                                        checked={connectionParams.options?.allowCleartextAuth === true}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            options: {
                                                                ...connectionParams.options,
                                                                allowCleartextAuth: e.target.checked ? true : undefined,
                                                            },
                                                        })}
                                                        className="mt-0.5 rounded border-gray-300 dark:border-gray-600"
                                                    />
                                                    <span>{t('connection.swiftAllowCleartextAuth')}</span>
                                                </label>
                                            )}
                                            {swiftSecurity?.level === 'warning' && swiftSecurity.titleKey === 'statusBar.filesInClear' && (
                                                <p className="mt-2 flex items-start gap-1.5 text-xs text-amber-600 dark:text-amber-400">
                                                    <swiftSecurity.icon size={14} className="mt-0.5 shrink-0" />
                                                    <span>{t(swiftSecurity.titleKey)}</span>
                                                </p>
                                            )}
                                        </div>
                                    </div>
                                    {renderRightColumn({
                                        disabled: !connectionParams.username || !connectionParams.password,
                                        buttonColorClass: 'bg-purple-600 hover:bg-purple-700',
                                    })}
                                    </div>
                                ) : protocol === 'webdav' && selectedProviderId === 'megacmd-webdav' ? (
                                    /* MEGAcmd local anonymous WebDAV */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                        <div className="space-y-4">
                                            <CollapsibleSetupBox
                                                key="megacmd-webdav-setup"
                                                title={t('connection.forms.megacmdSetupFirst')}
                                                tone="red"
                                                bridgeState={bridgeUiState}
                                                isBridge
                                            >
                                                <ol className="list-decimal list-inside space-y-1">
                                                    {(selectedProvider?.setupInstructions || []).map((step) => (
                                                        <li key={step}>{presetText(step)}</li>
                                                    ))}
                                                </ol>
                                            </CollapsibleSetupBox>
                                            <div>
                                                <div className="flex items-center justify-between gap-2 mb-1.5">
                                                    <label className="block text-sm font-medium">{t('connection.endpointUrl')}</label>
                                                    <button
                                                        type="button"
                                                        onClick={handleFetchMegaWebdavUrl}
                                                        disabled={megaWebdavFetching}
                                                        className="inline-flex items-center gap-1 text-xs text-red-600 hover:text-red-700 dark:text-red-400 dark:hover:text-red-300 disabled:opacity-50 disabled:cursor-not-allowed"
                                                        title={t('connection.forms.megacmdFetchUrlTitle', { cmd: 'mega-webdav /' })}
                                                    >
                                                        {megaWebdavFetching ? <Loader2 size={11} className="animate-spin" /> : <RefreshCw size={11} />}
                                                        {t('connection.forms.fetchUrl')}
                                                    </button>
                                                </div>
                                                <input
                                                    type="url"
                                                    value={connectionParams.server}
                                                    onChange={(e) => {
                                                        const endpoint = e.target.value;
                                                        onConnectionParamsChange({
                                                            ...connectionParams,
                                                            server: endpoint,
                                                            username: '',
                                                            password: '',
                                                            port: parseEndpointPort(endpoint, connectionParams.port || 4443),
                                                            options: { ...(connectionParams.options || {}), anonymous: true },
                                                        });
                                                    }}
                                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm focus:ring-2 focus:ring-red-500 focus:border-red-500"
                                                    placeholder="http://127.0.0.1:4443/"
                                                    autoFocus
                                                />
                                                {megaWebdavError && (
                                                    <p className="text-xs text-red-600 dark:text-red-400 mt-1">{megaWebdavError}</p>
                                                )}
                                                <p className="text-xs text-gray-500 mt-1">
                                                    {t('connection.forms.megacmdWebdavHint', { cmd: 'mega-webdav /' })}
                                                </p>
                                            </div>
                                        </div>

                                        {renderRightColumn({
                                            // Endpoint may be left blank: buildProviderParams runs
                                            // `mega-webdav /` on connect and fills it itself (#215).
                                            disabled: false,
                                            buttonColorClass: 'bg-red-600 hover:bg-red-700',
                                            showCancelSaveAsNew: true,
                                        })}
                                    </div>
                                ) : (
                                    /* Traditional connection fields (FTP/S3/WebDAV): 2-column layout */
                                    <div className="grid grid-cols-2 gap-6 items-start">
                                    {/* LEFT COLUMN: Connection fields */}
                                    <div className="space-y-3">
                                        {/* Provider-specific setup steps (S3Drive, Filen Desktop S3, etc.).
                                            Collapsible; for local-bridge providers it auto-collapses once
                                            the bridge is active (idea D). bridgeUiState is undefined for
                                            non-bridge providers, so those just default to open. */}
                                        {selectedProvider?.setupInstructions && selectedProvider.setupInstructions.length > 0 && !editingProfileId && (
                                            <CollapsibleSetupBox
                                                key={`setup-${selectedProviderId || selectedProvider.name}`}
                                                title={t('protocol.setupSteps', { provider: selectedProvider.name })}
                                                tone="amber"
                                                bridgeState={bridgeUiState}
                                                isBridge={isBridgeMode}
                                            >
                                                <ol className="list-decimal list-inside space-y-1">
                                                    {selectedProvider.setupInstructions.map((step) => (
                                                        <li key={step}>{presetText(step)}</li>
                                                    ))}
                                                </ol>
                                                {selectedProvider.helpUrl && (
                                                    <>
                                                    <a
                                                        href={selectedProvider.helpUrl}
                                                        target="_blank"
                                                        rel="noopener noreferrer"
                                                        className="mt-2 inline-flex items-center gap-1 underline hover:no-underline"
                                                    >
                                                        <ExternalLink size={11} />
                                                        {t('protocol.openProviderDocs', { provider: selectedProvider.name })}
                                                    </a>
                                                    <CopyLinkButton url={selectedProvider.helpUrl} size={11} />
                                                    </>
                                                )}
                                            </CollapsibleSetupBox>
                                        )}
                                        {(() => {
                                            const isNonGenericS3 = protocol === 's3' && selectedProviderId && !getProviderById(selectedProviderId)?.isGeneric;
                                            // An address the user completes is no managed endpoint: it is
                                            // shown here, with its help, and not in Advanced Options.
                                            const serverHelp = selectedProvider?.serverCompletedByUser
                                                ? selectedProvider.fields?.find(f => f.key === 'server')?.helpText : undefined;
                                            const hasPresetServer = selectedProvider && selectedProvider.defaults?.server && !selectedProvider.isGeneric
                                                && !selectedProvider.serverCompletedByUser;
                                            // Reinforce the preset: a preset endpoint stays hidden from the
                                            // main form in EVERY mode (add and edit), so switching modes in
                                            // edit behaves like add and the managed endpoint is never shown
                                            // as an editable top-level field. It remains reachable, unlock-
                                            // gated, in Advanced Options below for the rare case the provider
                                            // changes its endpoint before the app ships an update.
                                            const hideServerField = hasPresetServer;
                                            // Z.4.5 R1: providers that mark `serverLocked: true` keep
                                            // the server/port row hidden in EVERY mode (including edit),
                                            // because their endpoint is fully managed by AeroFTP and
                                            // exposing it would confuse rather than help.
                                            const serverLocked = !!selectedProvider?.serverLocked;
                                            if (isNonGenericS3) return null;
                                            if (hideServerField) return null; // Shown in Advanced Options below
                                            if (serverLocked) return null;
                                            if (selectedProviderId === 'infinicloud') return null; // Rendered inside InfiniCloud mode selector block
                                            // AeroShare friend: the AeroFTP-ID is the identity, fixed by the
                                            // handshake and not user-editable, and there is no port. Show it
                                            // read-only on its own row (no Port column).
                                            if (isPeer) return (
                                                <div>
                                                    <label className="block text-sm font-medium mb-1.5">{getServerLabel()}</label>
                                                    <input
                                                        type="text"
                                                        value={connectionParams.server}
                                                        readOnly
                                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono opacity-80 cursor-not-allowed"
                                                    />
                                                </div>
                                            );
                                            return (
                                                <div>
                                                <div className="flex gap-2">
                                                    <div className="flex-1 min-w-0">
                                                        <div className="flex items-center gap-2 mb-1.5">
                                                            <label className="block text-sm font-medium">
                                                                {getServerLabel()}
                                                            </label>
                                                        </div>
                                                        <input
                                                            type="text"
                                                            value={connectionParams.server}
                                                            onChange={(e) => onConnectionParamsChange({ ...connectionParams, server: e.target.value })}
                                                            className={`w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm ${hasPresetServer ? 'opacity-70 cursor-not-allowed' : ''}`}
                                                            placeholder={getServerPlaceholder()}
                                                            readOnly={!!hasPresetServer}
                                                        />
                                                    </div>
                                                    <div className="w-24">
                                                        <label className="block text-sm font-medium mb-1.5">{t('connection.port')}</label>
                                                        <input
                                                            type="number"
                                                            value={connectionParams.port || getDefaultPort(protocol)}
                                                            onChange={(e) => onConnectionParamsChange({ ...connectionParams, port: parseInt(e.target.value) || getDefaultPort(protocol) })}
                                                            className={`w-full px-3 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm text-center ${hasPresetServer ? 'opacity-70 cursor-not-allowed' : ''}`}
                                                            min={1}
                                                            max={65535}
                                                            readOnly={!!hasPresetServer}
                                                        />
                                                    </div>
                                                </div>
                                                {serverHelp && <p className="text-xs text-gray-500 mt-1">{presetText(serverHelp)}</p>}
                                                </div>
                                            );
                                        })()}
                                        {/* InfiniCloud: connection mode selector (before credentials) */}
                                        {selectedProviderId === 'infinicloud' && (
                                            <div className="space-y-2">
                                                <label className="block text-xs font-medium text-gray-500 uppercase tracking-wide">
                                                    {t('protocol.infinicloudConnectionMode')}
                                                </label>
                                                <div className="grid grid-cols-2 gap-2">
                                                    {(['webdav', 'api'] as const).map((mode) => {
                                                        const isActive = (connectionParams.options?.infinicloud_mode || 'webdav') === mode;
                                                        // Issue #215: InfiniCloud WebDAV <-> API is the same
                                                        // account reached two ways, like MEGA native/MEGAcmd, so
                                                        // it can be switched and saved in place while editing.
                                                        // The previous edit-lock left a saved profile stuck on
                                                        // whichever mode it was created with.
                                                        return (
                                                            <button
                                                                key={mode}
                                                                type="button"
                                                                onClick={() => onConnectionParamsChange({
                                                                    ...connectionParams,
                                                                    options: {
                                                                        ...connectionParams.options,
                                                                        infinicloud_mode: mode,
                                                                        ...(mode === 'webdav' ? { apiKey: undefined } : {}),
                                                                    },
                                                                })}
                                                                className={`rounded-lg border px-3 py-3 text-left transition-colors ${
                                                                    isActive
                                                                        ? 'border-blue-500 bg-blue-500/10 text-blue-700 dark:text-blue-300'
                                                                        : 'border-gray-300 bg-white text-gray-700 hover:border-blue-300 dark:border-gray-600 dark:bg-gray-800 dark:text-gray-300 dark:hover:border-blue-500/60'
                                                                }`}
                                                            >
                                                                <div className="text-sm font-medium">
                                                                    {mode === 'webdav'
                                                                        ? t('protocol.infinicloudModeWebdav')
                                                                        : t('protocol.infinicloudModeApi')}
                                                                </div>
                                                                <p className="mt-1 text-xs opacity-80">
                                                                    {mode === 'webdav'
                                                                        ? t('protocol.infinicloudModeWebdavDesc')
                                                                        : t('protocol.infinicloudModeApiDesc')}
                                                                </p>
                                                            </button>
                                                        );
                                                    })}
                                                </div>
                                            </div>
                                        )}
                                        {!telnyxKeyOnly && (
                                        <div>
                                            {renderUsernameLabel()}
                                            <div className="relative">
                                                <input
                                                    type="text"
                                                    value={connectionParams.username}
                                                    onChange={(e) => onConnectionParamsChange({ ...connectionParams, username: e.target.value })}
                                                    className={`w-full px-4 py-2.5 ${isFilenDesktopBridge ? 'pr-12' : ''} bg-gray-50 dark:bg-gray-700 border ${usernamePatternIssue ? 'border-amber-500' : 'border-gray-300 dark:border-gray-600'} rounded-lg text-sm`}
                                                    placeholder={getUsernamePlaceholder()}
                                                    maxLength={isFilenDesktopBridge ? FILEN_BRIDGE_MAX_LENGTH : undefined}
                                                    aria-invalid={!!filenBridgeCredentialIssue || !!usernamePatternIssue}
                                                />
                                                {isFilenDesktopBridge && (
                                                    <InlinePasswordGenerator
                                                        preset="compatible"
                                                        onGenerated={(value) => onConnectionParamsChange({ ...connectionParams, username: value })}
                                                        className="absolute right-3 top-1/2 -translate-y-1/2"
                                                    />
                                                )}
                                            </div>
                                            {!isFilenDesktopBridge && usernamePatternIssue ? (
                                                <p className="mt-1.5 text-xs text-amber-600 dark:text-amber-400" role="alert">{t(usernamePatternIssue)}</p>
                                            ) : !isFilenDesktopBridge && usernameField?.helpText && (
                                                <p className="text-xs text-gray-500 mt-1">{presetText(usernameField.helpText)}</p>
                                            )}
                                            {/* The S3 server takes fewer characters in the access key than in the secret. */}
                                            {isFilenDesktopS3 && filenCredentialRules(filenUsernameIssue, FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS)}
                                        </div>
                                        )}
                                        {/* Password: not applicable to an AeroShare friend (peer carries
                                            no password; the binding rides in options.peer*). */}
                                        {!isPeer && (
                                        <div>
                                            {renderPasswordLabel()}
                                            <div className="relative">
                                                <input
                                                    type={showPassword ? 'text' : 'password'}
                                                    data-clipboard-secret="true"
                                                    value={connectionParams.password}
                                                    onChange={(e) => onConnectionParamsChange({ ...connectionParams, password: e.target.value })}
                                                    className={`w-full px-4 py-2.5 ${isFilenDesktopBridge ? 'pr-20' : 'pr-12'} bg-gray-50 dark:bg-gray-700 border rounded-lg text-sm ${filenBridgeCredentialIssue ? 'border-amber-500' : passwordPatternIssue ? 'border-amber-500' : 'border-gray-300 dark:border-gray-600'}`}
                                                    placeholder={protocol === 's3' && passwordField?.placeholder ? presetText(passwordField.placeholder) : t('connection.passwordPlaceholder')}
                                                    maxLength={isFilenDesktopBridge ? FILEN_BRIDGE_MAX_LENGTH : undefined}
                                                    aria-invalid={!!filenBridgeCredentialIssue || !!passwordPatternIssue}
                                                />
                                                {isFilenDesktopBridge && (
                                                    <InlinePasswordGenerator
                                                        preset="compatible"
                                                        onGenerated={(value) => onConnectionParamsChange({ ...connectionParams, password: value })}
                                                        className="absolute right-9 top-1/2 -translate-y-1/2"
                                                    />
                                                )}
                                                <button data-agent="deny" tabIndex={-1} type="button" onClick={() => setShowPassword(!showPassword)} className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300">
                                                    {showPassword ? <EyeOff size={18} /> : <Eye size={18} />}
                                                </button>
                                            </div>
                                            {!isFilenDesktopBridge && passwordPatternIssue ? (
                                                <p className="mt-1.5 text-xs text-amber-600 dark:text-amber-400" role="alert">{t(passwordPatternIssue)}</p>
                                            ) : !isFilenDesktopBridge && passwordField?.helpText && (
                                                <p className="text-xs text-gray-500 mt-1">{presetText(passwordField.helpText)}</p>
                                            )}
                                            {isFilenDesktopBridge && filenCredentialRules(isFilenDesktopS3 ? filenPasswordIssue : filenBridgeCredentialIssue, filenRejectedCharacters)}
                                        </div>
                                        )}

                                        {/* InfiniCloud: mode-dependent fields (server+port for WebDAV, API key for REST API) */}
                                        {selectedProviderId === 'infinicloud' && (
                                            connectionParams.options?.infinicloud_mode === 'api' ? (
                                                <div>
                                                    <label className="block text-sm font-medium mb-1.5">{t('ai.settings.apiKey')}</label>
                                                    <input
                                                        type="text"
                                                        data-clipboard-secret="true"
                                                        value={connectionParams.options?.apiKey || ''}
                                                        onChange={(e) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            options: { ...connectionParams.options, apiKey: e.target.value.trim() },
                                                        })}
                                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                                        placeholder="FEF5078EA41D182EEF89A21E034BD680"
                                                    />
                                                    <p className="text-xs text-gray-400 dark:text-gray-500 mt-1">
                                                        {t('protocol.infinicloudApiKeyHint')}
                                                    </p>
                                                    <div className="mt-2 bg-blue-50 dark:bg-blue-900/10 p-3 rounded-lg border border-blue-100 dark:border-blue-900/30 text-xs text-blue-800 dark:text-blue-200">
                                                        <p className="font-medium mb-1">{t('protocol.infinicloudApiInfoTitle')}</p>
                                                        <p className="opacity-80">{t('protocol.infinicloudApiInfoDesc')}</p>
                                                    </div>
                                                </div>
                                            ) : (
                                                <div>
                                                    <div className="flex gap-2">
                                                        <div className="flex-1 min-w-0">
                                                            <label className="block text-sm font-medium mb-1.5">{getServerLabel()}</label>
                                                            <input
                                                                type="text"
                                                                value={connectionParams.server}
                                                                onChange={(e) => onConnectionParamsChange({ ...connectionParams, server: e.target.value })}
                                                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                                                placeholder="https://davXXX.teracloud.jp/dav/"
                                                            />
                                                        </div>
                                                        <div className="w-24">
                                                            <label className="block text-sm font-medium mb-1.5">{t('connection.port')}</label>
                                                            <input
                                                                type="number"
                                                                value={connectionParams.port || 443}
                                                                onChange={(e) => onConnectionParamsChange({ ...connectionParams, port: parseInt(e.target.value) || 443 })}
                                                                className="w-full px-3 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm text-center"
                                                                min={1}
                                                                max={65535}
                                                            />
                                                        </div>
                                                    </div>
                                                    <ResetEndpointLink
                                                        provider={selectedProvider}
                                                        params={connectionParams}
                                                        fallbackPort={443}
                                                        // This server input stays empty while blank.
                                                        blankShowsDefault={false}
                                                        onReset={(def) => onConnectionParamsChange({
                                                            ...connectionParams,
                                                            server: def.server,
                                                            // A preset without its own port resets to the
                                                            // fallback, not to the custom one being edited.
                                                            port: def.port ?? 443,
                                                        })}
                                                    />
                                                </div>
                                            )
                                        )}

                                        {/* Protocol-specific fields */}
                                        <ProtocolFields
                                            protocol={protocol || 'ftp'}
                                            options={connectionParams.options || {}}
                                            server={connectionParams.server}
                                            port={connectionParams.port}
                                            onEndpointReset={(options, port) => onConnectionParamsChange({ ...connectionParams, options, port })}
                                            onEndpointCleared={(options) => onConnectionParamsChange({ ...connectionParams, server: '', options })}
                                            onChange={(options) => onConnectionParamsChange({ ...connectionParams, options })}
                                            disabled={loading}
                                            onBrowseKeyFile={isSshProtocol(protocol) ? handleBrowseSshKey : undefined}
                                            selectedProviderId={selectedProviderId}
                                            isEditing={!!editingProfileId}
                                            presetUnlocked={presetUnlocked}
                                            onPresetUnlock={(field) => setPresetUnlocked(prev => ({ ...prev, [field]: true }))}
                                            discoverS3Targets={() => discoverConnectionTargets('s3')}
                                            canDiscoverS3Targets={isFilenDesktopBridge || (!!connectionParams.username && !!connectionParams.password)}
                                            s3DiscoveryResetKey={discoveryRequestResetKey('s3', connectionParams, discoveryEditContext())}
                                        />
                                        {/* Advanced Options: hidden server/port for preset WebDAV, hidden endpoint for preset S3 */}
                                        {(() => {
                                            // Surface the accordion in EVERY mode (add and edit): the main
                                            // Server/Port row is hidden for a preset provider in both, so edit
                                            // must expose the managed endpoint here too (collapsed, unlock-
                                            // gated), matching add mode and keeping it overridable.
                                            const hasPresetServer = selectedProvider && selectedProvider.defaults?.server && !selectedProvider.isGeneric
                                                && !selectedProvider.serverCompletedByUser;
                                            // Z.4.5 R1: providers marked `serverLocked` ALWAYS surface the
                                            // accordion (even in edit mode) because the main Server/Port
                                            // row is unconditionally hidden for them. Without this branch
                                            // the operator would have no way to inspect or override the
                                            // managed endpoint at all.
                                            const serverLocked = !!selectedProvider?.serverLocked;
                                            const showForLocked = serverLocked && selectedProvider?.defaults?.server;
                                            if ((!hasPresetServer && !showForLocked) || protocol === 's3') return null;
                                            return (
                                                <div className="pt-1">
                                                    <button
                                                        type="button"
                                                        onClick={() => setShowAdvanced(!showAdvanced)}
                                                        className="flex items-center gap-1.5 text-xs text-gray-400 hover:text-gray-500 dark:text-gray-500 dark:hover:text-gray-400 transition-colors"
                                                    >
                                                        <Settings size={12} />
                                                        <span>{t('protocol.advanced')}</span>
                                                        <ChevronDown size={12} className={`transition-transform duration-200 ${showAdvanced ? 'rotate-180' : ''}`} />
                                                    </button>
                                                    {showAdvanced && (
                                                        <div className="mt-2 space-y-2 pl-0.5">
                                                            <div className="flex gap-2">
                                                                <div className="flex-1 min-w-0">
                                                                    <label className="block text-xs font-medium mb-1 text-gray-500">{getServerLabel()}</label>
                                                                    <input
                                                                        type="text"
                                                                        value={connectionParams.server || selectedProvider?.defaults?.server || ''}
                                                                        onChange={(e) => onConnectionParamsChange({ ...connectionParams, server: e.target.value })}
                                                                        disabled={!advancedUnlocked}
                                                                        className={`w-full px-3 py-2 border rounded-lg text-sm ${advancedUnlocked ? 'bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600' : 'bg-gray-100 dark:bg-gray-800 border-gray-200 dark:border-gray-700 text-gray-400 dark:text-gray-500 cursor-not-allowed'}`}
                                                                        placeholder={selectedProvider?.defaults?.server || ''}
                                                                    />
                                                                </div>
                                                                <div className="w-20">
                                                                    <label className="block text-xs font-medium mb-1 text-gray-500">{t('connection.port')}</label>
                                                                    <input
                                                                        type="number"
                                                                        value={connectionParams.port || selectedProvider?.defaults?.port || getDefaultPort(protocol)}
                                                                        onChange={(e) => onConnectionParamsChange({ ...connectionParams, port: parseInt(e.target.value) || getDefaultPort(protocol) })}
                                                                        disabled={!advancedUnlocked}
                                                                        className={`w-full px-2 py-2 border rounded-lg text-sm text-center ${advancedUnlocked ? 'bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600' : 'bg-gray-100 dark:bg-gray-800 border-gray-200 dark:border-gray-700 text-gray-400 dark:text-gray-500 cursor-not-allowed'}`}
                                                                        min={1}
                                                                        max={65535}
                                                                    />
                                                                </div>
                                                            </div>
                                                            <ResetEndpointLink
                                                                provider={selectedProvider}
                                                                params={connectionParams}
                                                                fallbackPort={getDefaultPort(protocol)}
                                                                // The input above shows the default while blank.
                                                                blankShowsDefault
                                                                onReset={(def) => onConnectionParamsChange({
                                                                    ...connectionParams,
                                                                    server: def.server,
                                                                    // A preset without its own port resets to the
                                                                    // protocol's default, not to the custom one.
                                                                    port: def.port ?? getDefaultPort(protocol),
                                                                })}
                                                            />
                                                            {!advancedUnlocked && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => setShowAdvancedWarning(true)}
                                                                    className="inline-flex items-center gap-1 text-xs text-blue-500 hover:text-blue-600 dark:text-blue-400 dark:hover:text-blue-300"
                                                                >
                                                                    <Pencil size={10} />
                                                                    {t('common.edit')}
                                                                </button>
                                                            )}
                                                            {/* Warning mini-modal */}
                                                            {showAdvancedWarning && (
                                                                <div className="p-3 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-700/50 rounded-lg">
                                                                    <p className="text-xs text-amber-700 dark:text-amber-300 mb-2">
                                                                        <Shield size={12} className="inline mr-1 -mt-0.5" />
                                                                        {t('protocol.advancedWarning')}
                                                                    </p>
                                                                    <div className="flex gap-2">
                                                                        <button
                                                                            type="button"
                                                                            onClick={() => { setAdvancedUnlocked(true); setShowAdvancedWarning(false); }}
                                                                            className="px-3 py-1 text-xs bg-amber-500 hover:bg-amber-600 text-white rounded-md transition-colors"
                                                                        >
                                                                            {t('protocol.advancedUnlock')}
                                                                        </button>
                                                                        <button
                                                                            type="button"
                                                                            onClick={() => setShowAdvancedWarning(false)}
                                                                            className="px-3 py-1 text-xs text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-300"
                                                                        >
                                                                            {t('common.cancel')}
                                                                        </button>
                                                                    </div>
                                                                </div>
                                                            )}
                                                        </div>
                                                    )}
                                                </div>
                                            );
                                        })()}
                                    </div>
                                    {/* RIGHT COLUMN: Paths, Save, Buttons (shared renderRightColumn) */}
                                    {renderRightColumn({
                                        disabled: ((protocol === 's3' || protocol === 'azure') && !connectionParams.options?.bucket),
                                        buttonColorClass: 'bg-blue-600 hover:bg-blue-700',
                                        remotePathPlaceholder: selectedProviderId === 'sourceforge' ? '/home/frs/project/your-project/' : protocol === 's3' ? '/remote-folder' : protocol === 'azure' ? '/remote-folder' : '/remote-folder',
                                        showCancelSaveAsNew: true,
                                    })}
                                    </div>
                                )}
                            </>
                        )}
                    </div>
                    {/* Card footer: provider connectVia + links */}
                    {(() => {
                        if (!selectedProvider || selectedProvider.isGeneric) return null;
                        const proto = protocol === 's3' ? 'S3' : protocol === 'webdav' ? 'WebDAV' : null;
                        if (!proto) return null;
                        const footerText = t('protocol.connectVia', { name: selectedProvider.name, protocol: proto });
                        return (
                            <div className="-mx-6 -mb-6 mt-4 px-6 py-3 bg-gray-50/80 dark:bg-white/[0.02] border-t border-gray-100 dark:border-gray-700/50 rounded-b-lg">
                                <div className="flex items-center flex-wrap gap-x-2 gap-y-1 text-xs">
                                    <span className="inline-flex items-center gap-1.5 text-gray-500 dark:text-gray-400">
                                        <Cloud size={12} />
                                        {footerText}
                                    </span>
                                </div>
                            </div>
                        );
                    })()}
                </div>

                {/* Skip to File Manager: accessible via status bar AeroFile button */}
            </div> {/* Close form wrapper */}

            {active && protonSwitchPrompt && (
                <ProtonModeSwitchDialog
                    profileName={protonSwitchPrompt.name}
                    plan={protonSwitchPrompt.plan}
                    onConfirm={() => { protonSwitchPrompt.resolve(true); setProtonSwitchPrompt(null); }}
                    onCancel={() => { protonSwitchPrompt.resolve(false); setProtonSwitchPrompt(null); }}
                />
            )}
            {active && gitHubAlert && (
                <AlertDialog
                    title={gitHubAlert.title}
                    message={gitHubAlert.message}
                    type={gitHubAlert.type}
                    onClose={() => setGitHubAlert(null)}
                />
            )}
            {active && showIconPicker && (
                <IconPickerDialog
                    onSelect={(dataUrl) => setCustomIconForSave(dataUrl)}
                    onClose={() => setShowIconPicker(false)}
                    currentIcon={customIconForSave || faviconForSave}
                    detectedFavicon={faviconForSave}
                    customIconsOnly={hasProviderLogoForSave}
                    onRescan={async () => {
                        // Live re-detection: re-runs the same Tauri commands as
                        // the auto-detection hook, so a favicon that changed on
                        // the server after the first connection shows up here.
                        // Operates on the active FTP/provider state, so this only
                        // returns a meaningful result when the editing server
                        // has a live connection: otherwise it returns null.
                        const proto = connectionParams.protocol || 'ftp';
                        const SERVER_PROTOCOLS = new Set(['ftp', 'ftps']);
                        const PROVIDER_PROTOCOLS = new Set(['sftp', 'scp', 's3', 'webdav']);
                        if (!SERVER_PROTOCOLS.has(proto) && !PROVIDER_PROTOCOLS.has(proto)) return null;
                        const command = PROVIDER_PROTOCOLS.has(proto) ? 'detect_provider_favicon' : 'detect_server_favicon';
                        const searchPaths: string[] = [];
                        const initial = editingProfile?.initialPath || quickConnectDirs?.remoteDir;
                        if (initial) searchPaths.push(initial);
                        if (!searchPaths.includes('/')) searchPaths.push('/');
                        try {
                            return await invoke<string | null>(command, { searchPaths });
                        } catch (e) {
                            logger.warn('rescan-favicon failed', e);
                            return null;
                        }
                    }}
                />
            )}
            {active && gitHubDeviceFlow && (
                <div className="fixed inset-0 bg-black/50 backdrop-blur-sm flex items-center justify-center z-50" role="dialog" aria-modal="true" aria-label={t('github.authTitle')}>
                    <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl max-w-md w-full mx-4 overflow-hidden animate-scale-in">
                        <div className="p-5 border-b border-gray-200 dark:border-gray-700">
                            <h3 className="text-base font-semibold text-gray-900 dark:text-gray-100">{t('github.authTitle')}</h3>
                            <p className="text-sm text-gray-600 dark:text-gray-400 mt-1">
                                {t('github.deviceFlowHint')}
                            </p>
                        </div>
                        <div className="p-5 space-y-4">
                            <div>
                                <div className="text-xs uppercase tracking-wide text-gray-500 mb-1">{t('github.deviceCode')}</div>
                                <div className="px-4 py-3 rounded-lg bg-gray-100 dark:bg-gray-700 text-lg font-mono tracking-[0.3em] text-center text-gray-900 dark:text-gray-100">
                                    {gitHubDeviceFlow.userCode}
                                </div>
                            </div>
                            <a href={gitHubDeviceFlow.verificationUri} target="_blank" rel="noopener noreferrer" className="inline-flex items-center gap-2 text-sm text-[var(--color-accent)] hover:underline">
                                <ExternalLink size={14} />
                                {gitHubDeviceFlow.verificationUri}
                            </a>
                            <CopyLinkButton url={gitHubDeviceFlow.verificationUri} size={14} />
                        </div>
                        <div className="flex justify-end gap-2 px-5 py-3 bg-gray-50 dark:bg-gray-800/50 border-t border-gray-200 dark:border-gray-700">
                            <button
                                onClick={() => {
                                    setGitHubDeviceFlow(null);
                                    setGitHubDeviceFlowLoading(false);
                                }}
                                className="px-4 py-2 text-sm text-gray-600 dark:text-gray-400 hover:bg-gray-100 dark:hover:bg-gray-700 rounded-lg transition-colors"
                            >
                                {t('common.cancel')}
                            </button>
                            <button
                                onClick={async () => {
                                    try {
                                        setGitHubDeviceFlowLoading(true);
                                        // SEC-GH-001: Token held backend-side, never returned to frontend
                                        const result = await invoke<{ success: boolean }>('github_device_flow_complete', {
                                            deviceCode: gitHubDeviceFlow.deviceCode,
                                            interval: gitHubDeviceFlow.interval,
                                        });
                                        if (result.success) {
                                            // Store token in vault for multi-repo reuse (backend already holds it)
                                            await invoke('github_store_pat_from_held').catch((e: unknown) => console.error('Failed to store token in vault:', e));
                                            setHasVaultToken(true);
                                            // Password left empty: backend injects held token during connect
                                            onConnectionParamsChange({ ...connectionParams, password: '' });
                                        }
                                        setGitHubDeviceFlow(null);
                                        setGitHubAlert({
                                            title: t('github.authTitle'),
                                            message: t('github.alreadyAuthorized'),
                                            type: 'info',
                                        });
                                    } catch (err) {
                                        console.error('Device Flow completion failed:', err);
                                        setGitHubAlert({
                                            title: t('github.authTitle'),
                                            message: t('github.authorizationFailed', { error: String(err) }),
                                            type: 'error',
                                        });
                                    } finally {
                                        setGitHubDeviceFlowLoading(false);
                                    }
                                }}
                                className="px-4 py-2 text-sm text-white bg-[var(--color-accent)] rounded-lg hover:opacity-90 transition-colors inline-flex items-center gap-2"
                            >
                                {gitHubDeviceFlowLoading && <Loader2 size={14} className="animate-spin" />}
                                {t('github.confirmAuthorized')}
                            </button>
                        </div>
                    </div>
                </div>
            )}
        </CopyableFormFields>
        {/* Rebex demo server disclaimer */}
        {connectionParams.server === 'test.rebex.net' && (
            <div className="mt-3">
                <p className="text-center text-xs text-gray-400 dark:text-gray-500 flex items-center justify-center gap-1.5 flex-wrap">
                    <Info size={12} className="shrink-0" />
                    <span>{t('protocol.rebexDemoDisclaimer')}</span>
                    <a href="https://www.rebex.net" target="_blank" rel="noopener noreferrer" className="inline-flex items-center gap-1 text-blue-400 hover:text-blue-300">
                        <ExternalLink size={10} />
                        rebex.net
                    </a>
                </p>
            </div>
        )}
        {/* Provider independence disclaimer: outside the cardMaxW container */}
        {(() => {
            const disclaimerProvider = selectedProvider ?? (protocol ? getProviderById(protocol) : null);
            const nameMap: Record<string, string> = { googledrive: 'Google Drive', dropbox: 'Dropbox', onedrive: 'OneDrive', box: 'Box', pcloud: 'pCloud Drive', zohoworkdrive: 'Zoho WorkDrive', yandexdisk: 'Yandex Disk', filen: 'Filen', internxt: 'Internxt', kdrive: 'kDrive', jottacloud: 'Jottacloud', drime: 'Drime', koofr: 'Koofr', opendrive: 'OpenDrive', github: 'GitHub', gitlab: 'GitLab', pixelunion: 'PixelUnion', proton: 'Proton Drive' };
            const providerName = disclaimerProvider?.name
                || nameMap[connectionParams.providerId || ''] || nameMap[protocol || ''];
            if (!providerName || (disclaimerProvider?.isGeneric && !connectionParams.providerId)) return null;
            const contactProtocols = new Set(['zohoworkdrive', 'koofr', 'jottacloud', 'infinicloud', 'jianguoyun']);
            const isContact = disclaimerProvider?.contactVerified || contactProtocols.has(protocol || '');
            return (
                <div className="mt-3 space-y-1">
                    <p className="text-center text-xs text-gray-400 dark:text-gray-500 flex items-center justify-center gap-1.5">
                        <Info size={12} className="shrink-0" />
                        <span>{t('protocol.independentProject', { provider: providerName })}</span>
                    </p>
                    {disclaimerProvider?.sponsorProgram && (
                        <p className="text-center text-xs text-gray-400 dark:text-gray-500 flex items-center justify-center gap-1.5">
                            <HandHeart size={12} className="shrink-0" />
                            <span>{t('protocol.sponsorProgram', { provider: providerName, program: disclaimerProvider.sponsorProgram })}</span>
                        </p>
                    )}
                    {isContact && (
                        <p className="text-center text-xs text-gray-400 dark:text-gray-500 flex items-center justify-center gap-1.5">
                            <ShieldCheck size={12} className="shrink-0 text-emerald-500" />
                            <span>{t('protocol.directContact', { provider: providerName })}</span>
                        </p>
                    )}
                </div>
            );
        })()}
        </>
    );
};

export default ConnectionScreen;
