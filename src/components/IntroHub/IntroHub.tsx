import { ConnectScope, type ProfileConnectOutcome, type RegisterProfileConnector } from '../../gui/connectScope';
import { useState, useCallback, useEffect, useMemo, useRef } from 'react';
import { ConnectionParams, ServerProfile } from '../../types';
import type { BackendMark, ConnectReceipt } from '../../utils/backendMark';
import { IntroHubHeader, FormTab } from './IntroHubHeader';
import { applyFormTabReorder } from './formTabReorder';
import { findOpenEditTab, markEditSessionEnded } from './editFormTabs';
import { MyServersPanel } from './MyServersPanel';
import { DiscoverPanel } from './DiscoverPanel';
import { PortableIsolationBanner } from './PortableIsolationBanner';
// CommandPalette removed: search is redundant with filter chips
import { ConnectionScreen } from '../ConnectionScreen';
import { GuardedCloseConfirm } from '../GuardedCloseConfirm';
import type { FormsGuard } from './formDraft';
import { isSaving, useFormTabClose } from './useFormTabClose';
import { ExportImportDialog } from '../ExportImportDialog';
import { getTotalServiceCount } from './discoverData';
import { getProviderById } from '../../providers';
import { newFormTabOptions } from './newFormTabOptions';
import { PaletteReadGuard } from './paletteReads';
import { useTranslation } from '../../i18n';
import { loadSavedServerProfilesWithAccount } from '../../utils/serverProfileStore';
import { accountChangeGeneration } from '../../utils/userPartitions';
import { appendImportedProfiles } from '../bridge/bridgeImportCommit';
import type { ProviderType } from '../../types';
import type { CatalogCategoryId } from '../../types/catalog';
import type { MtpDeviceInfo } from '../../types/aerofile';

const TAB_STATE_KEY = 'aeroftp-intro-active-tab';

interface QuickConnectDirs {
    remoteDir: string;
    localDir: string;
}

interface FormTabState extends FormTab {
    connectionParams: ConnectionParams;
    quickConnectDirs: QuickConnectDirs;
    originTab?: string;
    editSessionEnded?: boolean;
    /** Original label set at tab creation: used as fallback when server field is empty */
    defaultLabel: string;
    /** User-typed connection name: takes priority over server-derived label */
    userLabel?: string;
}

export interface IntroHubProps {
    vaultReady: boolean;
    /** False while a session is in the foreground and the hub is hidden
     *  (it stays mounted). Default true. */
    visible?: boolean;
    registerProfileConnector?: RegisterProfileConnector;
    connectionParams: ConnectionParams;
    quickConnectDirs: QuickConnectDirs;
    loading: boolean;
    onConnectionParamsChange: (params: ConnectionParams) => void;
    onQuickConnectDirsChange: (dirs: QuickConnectDirs) => void;
    onConnect: (overrideParams?: ConnectionParams) => void;
    onSavedServerConnect: (params: ConnectionParams, initialPath?: string, localInitialPath?: string, signInMark?: BackendMark, scope?: ConnectScope) => Promise<void | ProfileConnectOutcome>;
    /** Run a connect phase under a cancel token so Esc / "still connecting"
     *  Cancel aborts it. Threaded down to the My Servers OAuth connect path,
     *  which dispatches OAuth full-auth + connect itself (#360). */
    cancellableConnect?: <T,>(run: (connectToken: string) => Promise<T>, receipt?: ConnectReceipt) => Promise<T>;
    onSkipToFileManager: () => void;
    onAeroFile?: () => void;
    onAeroCloud?: () => void;
    isAeroCloudConfigured?: boolean;
    isAeroCloudConnected?: boolean;
    isAeroCloudPaused?: boolean;
    onOpenCloudPanel?: () => void;
    onConnectToUrl?: () => void;
    onOpenCrossProfile?: (opts?: { sourceId?: string; sourcePath?: string; destId?: string; destPath?: string }) => void;
    onOpenMountManager?: () => void;
    hasExistingSessions?: boolean;
    /** Number of open session tabs, shown as a count chip on the
     *  "Active Sessions" button. Issue #128-C. */
    sessionCount?: number;
    serversRefreshKey?: number;
    onServersChanged?: () => void;
    /** Profile ids that have at least one open session in the tab strip.
     *  Pulses the per-server health indicator so users can tell at a glance
     *  which saved server they are currently connected to. Issue #222. */
    activeProfileIds?: ReadonlySet<string>;
    /** Jump to the already-open session of a saved profile instead of opening a
     *  parallel connection, when its card shows the pulsing "active session"
     *  dot. Lets the card's connect button switch action (connect vs go-to
     *  session) and avoids a needless re-login / 2FA. Issue #128-C. */
    onActivateSession?: (savedServerId: string, scope?: ConnectScope) => boolean | Promise<boolean>;
    /** Saved-server profile id whose connect is in flight (incl. the post-2FA
     *  retry), so the card connect button keeps its spinner up. Issue #128-C. */
    connectingProfileId?: string | null;
    /** Close every open session for the given saved profile. Surfaces as the
     *  Disconnect entry in the server card context menu, gated on the profile
     *  being present in `activeProfileIds`. Issue #222. */
    onDisconnectProfile?: (profileId: string) => void | Promise<void>;
    /** APPENDIX-DEVICE-PROFILES Phase 3: open an attached MTP device for a
     *  saved device profile (fingerprint match already done in MyServersPanel). */
    onOpenMtpDeviceProfile?: (device: MtpDeviceInfo, profile: ServerProfile, scope?: ConnectScope) => void | Promise<void>;
    /** Puts the live session tab aside before a connect replaces its backend. */
    onParkActiveSession?: () => void;
    /** Receives how to ask whether an open form tab has unsaved changes. */
    formsGuardRef?: React.MutableRefObject<FormsGuard>;
}

function generateTabId(): string {
    return `form_${Date.now()}_${Math.random().toString(36).substr(2, 6)}`;
}

export function IntroHub(props: IntroHubProps) {
    const {
        loading,
        onConnectionParamsChange,
        onQuickConnectDirsChange,
        onConnect,
        onSavedServerConnect,
        cancellableConnect,
        onSkipToFileManager,
        onAeroFile,
        onAeroCloud,
        isAeroCloudConfigured,
        isAeroCloudConnected,
        isAeroCloudPaused,
        onOpenCloudPanel,
        onConnectToUrl,
        onOpenCrossProfile,
        onOpenMountManager,
        hasExistingSessions,
        sessionCount,
        serversRefreshKey,
        onServersChanged,
        activeProfileIds,
        onActivateSession,
        connectingProfileId,
        onDisconnectProfile,
        onOpenMtpDeviceProfile,
        onParkActiveSession,
    } = props;

    const t = useTranslation();

    // Active tab: 'my-servers' | 'discover' | formTab.id
    const [activeTab, setActiveTab] = useState<string>(() => {
        const stored = localStorage.getItem(TAB_STATE_KEY);
        return stored === 'discover' ? 'discover' : 'my-servers';
    });

    // The My Servers list, Discover and the profile Edit form all render inside
    // ONE scroll container (see the content wrapper below). A profile Edit form
    // is tall enough that reaching its Save button scrolls that shared container
    // down; on Save we return to the My Servers tab but the container keeps the
    // form's scroll offset, so the card grid lands scrolled under the header and
    // reads as "scroll is stuck". Reset the shared scroller to the top on every
    // tab change so each tab starts where it should.
    const contentScrollRef = useRef<HTMLDivElement | null>(null);
    useEffect(() => {
        if (contentScrollRef.current) contentScrollRef.current.scrollTop = 0;
    }, [activeTab]);

    // Dynamic form tabs
    const [formTabs, setFormTabs] = useState<FormTabState[]>([]);

    // The Discover search string is lifted here (Ehud #274) so switching tabs —
    // which unmounts DiscoverPanel — no longer wipes it. It lives in memory and
    // resets only when the app quits, exactly as requested.
    //
    // One string, not one per view: the grid and the table each used to keep
    // their own, so a term typed in one was gone after switching to the other
    // (Ehud #347). Both now render the same box, backed by this.
    const [discoverQuery, setDiscoverQuery] = useState('');

    // Command Palette
    // showPalette removed: CommandPalette was redundant with filter chips

    // Saved servers for Command Palette
    const [paletteServers, setPaletteServers] = useState<ServerProfile[]>([]);
    // The account paletteServers was read under, captured in that read; the
    // export dialog sends it so the backend refuses the export on a switch.
    const [paletteAccountId, setPaletteAccountId] = useState<number | null>(null);
    // Read guard: only the LATEST account-scoped read may commit its pair, and
    // only when the account did not change while it was in flight, so a stale
    // completion (e.g. one that answered after an account switch) is discarded
    // and a stale list can never reach the export.
    const paletteReadsRef = useRef(new PaletteReadGuard());
    // Load paletteServers and paletteAccountId TOGETHER from one account-scoped
    // read and store them as one coherent snapshot; clear both on error.
    const reloadPalette = useCallback(async (): Promise<void> => {
        const token = paletteReadsRef.current.begin();
        try {
            const read = await loadSavedServerProfilesWithAccount();
            if (!paletteReadsRef.current.isCurrent(token)) return;
            setPaletteServers(read.profiles);
            setPaletteAccountId(read.userId ?? null);
        } catch {
            if (!paletteReadsRef.current.isCurrent(token)) return;
            setPaletteServers([]);
            setPaletteAccountId(null);
        }
    }, []);
    useEffect(() => {
        void reloadPalette();
    }, [serversRefreshKey, reloadPalette]);

    // Export/Import dialog. `exportPreselect` holds the profile ids handed
    // over by a My Servers context menu "Export...": the dialog then opens
    // straight on the export step with those profiles selected.
    const [showExportImport, setShowExportImport] = useState(false);
    const [exportPreselect, setExportPreselect] = useState<string[] | null>(null);
    const openExportImport = useCallback(() => {
        setExportPreselect(null);
        setShowExportImport(true);
    }, []);
    const openExportForProfiles = useCallback(async (serverIds: string[]) => {
        // Reload list and account together from the vault so a profile saved a
        // moment ago is in the list the dialog selects from.
        await reloadPalette();
        setExportPreselect(serverIds);
        setShowExportImport(true);
    }, [reloadPalette]);
    const closeExportImport = useCallback(() => {
        setShowExportImport(false);
        setExportPreselect(null);
    }, []);

    // Persist static tab (not form tabs)
    useEffect(() => {
        if (activeTab === 'my-servers' || activeTab === 'discover') {
            localStorage.setItem(TAB_STATE_KEY, activeTab);
        }
    }, [activeTab]);

    // --- Tab handlers ---

    const handleTabChange = useCallback((tab: string) => {
        setActiveTab(tab);
    }, []);

    // "+ New" button -> switch to Discover
    const handleNewConnection = useCallback(() => {
        setActiveTab('discover');
    }, []);

    // Jump to Discover preselected on a specific category (used by empty-state shortcuts).
    // DiscoverPanel reads `aeroftp-discover-category` from localStorage on mount, and it
    // remounts on tab switch: so writing the key BEFORE switching tabs is enough.
    const handleJumpToCategory = useCallback((categoryId: CatalogCategoryId) => {
        try { localStorage.setItem('aeroftp-discover-category', categoryId); } catch { /* ignore */ }
        setActiveTab('discover');
    }, []);

    // Create a form tab from Discover (provider selection)
    const handleSelectProvider = useCallback((protocol: ProviderType, providerId?: string, demo?: { server: string; port: number; username: string; password: string }, openInBackground?: boolean) => {
        const id = generateTabId();
        // Apply provider defaults (server, port, basePath) when creating the tab
        const provider = providerId ? getProviderById(providerId) : undefined;
        const PROVIDER_NAMES: Record<string, string> = {
            pixelunion: 'PixelUnion',
            'mtp-portable': t('protocol.mtpName'),
        };
        const label = demo ? t('introHub.demoTabLabel', { protocol: protocol.toUpperCase() }) : (provider?.name || PROVIDER_NAMES[providerId || ''] || providerId || protocol.toUpperCase());
        const defaultLabel = t('introHub.newTabLabel', { name: label });
        const newTab: FormTabState = {
            id,
            label: defaultLabel,
            defaultLabel,
            protocol,
            providerId,
            connectionParams: {
                server: demo?.server || provider?.defaults?.server || '',
                username: demo?.username || '',
                password: demo?.password || '',
                protocol,
                // MTP device profiles use port 0 (no TCP host); connect is fingerprint match.
                port: protocol === 'mtp' ? 0 : (demo?.port || provider?.defaults?.port || undefined),
                providerId,
                options: newFormTabOptions(protocol, providerId),
            },
            quickConnectDirs: { remoteDir: provider?.defaults?.basePath || '', localDir: '' },
            originTab: activeTab,
        };
        setFormTabs(prev => [...prev, newTab]);
        // Middle-click (Ehud #274) opens the tab in the background: append it but
        // keep focus on Discover, like a browser's middle-click-opens-background.
        // A left-click still switches to the new tab as before.
        if (!openInBackground) setActiveTab(id);
    }, [activeTab, t]);

    // Create a form tab for editing a saved server
    const handleEdit = useCallback((profile: ServerProfile) => {
        // If a tab is still editing this server, switch to it (its draft may
        // be unsaved). A tab whose edit session ended no longer edits the
        // profile, so Edit opens a fresh tab from the current profile.
        const existing = findOpenEditTab(formTabs, profile.id);
        if (existing) {
            setActiveTab(existing.id);
            return;
        }

        const id = generateTabId();
        const editLabel = profile.name || profile.host || t('common.edit');
        const newTab: FormTabState = {
            id,
            label: editLabel,
            defaultLabel: editLabel,
            editingProfile: profile,
            protocol: profile.protocol,
            providerId: profile.providerId,
            connectionParams: {
                server: profile.host || '',
                port: profile.port || 21,
                username: profile.username || '',
                password: '',
                protocol: profile.protocol || 'ftp',
                options: profile.options || {},
                providerId: profile.providerId,
            },
            quickConnectDirs: {
                remoteDir: profile.initialPath || '',
                localDir: profile.localInitialPath || '',
            },
            originTab: activeTab,
        };
        setFormTabs(prev => [...prev, newTab]);
        setActiveTab(id);
    }, [formTabs, activeTab, t]);

    // Close a form tab: return to the tab that opened it
    const handleCloseFormTab = useCallback((tabId: string) => {
        setFormTabs(prev => {
            const closing = prev.find(ft => ft.id === tabId);
            const origin = closing?.originTab || 'my-servers';
            setActiveTab(current => current === tabId ? origin : current);
            return prev.filter(ft => ft.id !== tabId);
        });
    }, []);

    // Every close the user asks for goes through here: a tab with unsaved
    // changes is asked about first. A save or a connect closes its tab itself.
    const formTabIds = useMemo(() => formTabs.map(ft => ft.id), [formTabs]);
    const tabClose = useFormTabClose({ tabIds: formTabIds, close: handleCloseFormTab, activate: setActiveTab });
    const requestCloseFormTabs = tabClose.requestClose;
    const { draftOf } = tabClose;
    const { formsGuardRef } = props;
    useEffect(() => {
        if (!formsGuardRef) return;
        formsGuardRef.current = include => {
            const guards = formTabIds.map(id => isSaving(id) ? 'busy' : draftOf(id).guard(include));
            return guards.includes('dirty') ? 'dirty' : guards.includes('busy') ? 'busy' : null;
        };
        return () => { formsGuardRef.current = () => null; };
    }, [formsGuardRef, formTabIds, draftOf]);

    // Drag-to-reorder form tabs (Ehud #347). The header's FormTab type does
    // not carry connectionParams, so map the reordered ids back onto the
    // current FormTabState objects.
    const handleReorderFormTabs = useCallback((reordered: FormTab[]) => {
        setFormTabs(prev => applyFormTabReorder(prev, reordered));
    }, []);

    // Update form tab's connectionParams + derive dynamic tab label from server field.
    // When protocol changes (FTP↔SFTP switch), also update the tab's profile
    // metadata. The form itself stays mounted with its current draft.
    const updateFormTabParams = useCallback((tabId: string, params: ConnectionParams) => {
        setFormTabs(prev => prev.map(ft => {
            if (ft.id !== tabId) return ft;
            // Sync editingProfile.protocol when protocol switches
            let updatedProfile = ft.editingProfile;
            if (updatedProfile && params.protocol && params.protocol !== updatedProfile.protocol) {
                updatedProfile = { ...updatedProfile, protocol: params.protocol, port: params.port || updatedProfile.port };
            }
            // Only derive label from server if user hasn't set a connection name
            if (ft.userLabel) return { ...ft, connectionParams: params, editingProfile: updatedProfile };
            // Derive label from server field: strip protocol prefix, take hostname only
            const raw = params.server?.trim() || '';
            const cleaned = raw.replace(/^https?:\/\//, '').split('/')[0].split(':')[0];
            const provider = ft.providerId ? getProviderById(ft.providerId) : undefined;
            const defaultCleaned = provider?.defaults?.server?.replace(/^https?:\/\//, '').split('/')[0].split(':')[0];
            const isDefault = !cleaned || raw === provider?.defaults?.server || cleaned === defaultCleaned;
            const label = isDefault ? ft.defaultLabel : cleaned;
            return { ...ft, connectionParams: params, editingProfile: updatedProfile, label };
        }));
    }, []);

    // Update form tab label when user types a connection name (highest priority).
    // Empty name clears the override: label falls back to server hostname or default.
    const updateFormTabLabel = useCallback((tabId: string, name: string) => {
        setFormTabs(prev => prev.map(ft => {
            if (ft.id !== tabId) return ft;
            if (!name) {
                // Clear user override: derive from current server or default
                const raw = ft.connectionParams.server?.trim() || '';
                const cleaned = raw.replace(/^https?:\/\//, '').split('/')[0].split(':')[0];
                const provider = ft.providerId ? getProviderById(ft.providerId) : undefined;
                const defaultCleaned = provider?.defaults?.server?.replace(/^https?:\/\//, '').split('/')[0].split(':')[0];
                const isDefault = !cleaned || raw === provider?.defaults?.server || cleaned === defaultCleaned;
                return { ...ft, label: isDefault ? ft.defaultLabel : cleaned, userLabel: undefined };
            }
            return { ...ft, label: name, userLabel: name };
        }));
    }, []);

    // Update form tab's quickConnectDirs
    const updateFormTabDirs = useCallback((tabId: string, dirs: QuickConnectDirs) => {
        setFormTabs(prev => prev.map(ft => ft.id === tabId ? { ...ft, quickConnectDirs: dirs } : ft));
    }, []);

    // Command Palette
    const handleCommandPalette = useCallback(() => {
        // no-op: CommandPalette removed
    }, []);

    // Keyboard shortcuts
    useEffect(() => {
        const handler = (e: KeyboardEvent) => {
            if ((e.ctrlKey || e.metaKey) && e.key === '1') {
                e.preventDefault();
                handleTabChange('my-servers');
            } else if ((e.ctrlKey || e.metaKey) && e.key === '2') {
                e.preventDefault();
                handleTabChange('discover');
            } else if ((e.ctrlKey || e.metaKey) && e.key === 'n') {
                e.preventDefault();
                handleNewConnection();
            } else if (e.key === 'Escape') {
                // Close the active form tab if one is open. Skip when focus is
                // inside a text input/textarea/contenteditable so Esc still
                // serves its native role (closing native autocomplete, etc).
                const target = e.target as HTMLElement | null;
                const isEditable = !!target && (
                    target.tagName === 'INPUT' ||
                    target.tagName === 'TEXTAREA' ||
                    target.tagName === 'SELECT' ||
                    target.isContentEditable
                );
                if (isEditable) return;
                if (formTabs.some(ft => ft.id === activeTab)) {
                    e.preventDefault();
                    requestCloseFormTabs([activeTab]);
                }
            }
        };
        window.addEventListener('keydown', handler);
        return () => window.removeEventListener('keydown', handler);
    }, [handleTabChange, handleCommandPalette, handleNewConnection, formTabs, activeTab, requestCloseFormTabs]);

    return (
        <div className="w-full relative z-10 flex flex-col h-full rounded-lg border border-gray-200/50 dark:border-gray-700/50 shadow-2xl overflow-hidden">
            {/* The blur is a layer of its own: on the page itself it would hold every
                dialog opened from here, which covers the whole window, inside the page. */}
            <div className="absolute inset-0 -z-10 pointer-events-none rounded-lg bg-slate-50/50 dark:bg-gray-800/40 backdrop-blur-md" />
            {/* Tab Header */}
            <IntroHubHeader
                activeTab={activeTab}
                onTabChange={handleTabChange}
                onCommandPalette={handleCommandPalette}
                formTabs={formTabs}
                onCloseFormTabs={requestCloseFormTabs}
                onReorderFormTabs={handleReorderFormTabs}
                hasExistingSessions={hasExistingSessions}
                sessionCount={sessionCount}
                onSkipToFileManager={onSkipToFileManager}
                onAeroCloud={onAeroCloud}
                onAeroFile={onAeroFile}
                isAeroCloudConnected={isAeroCloudConnected}
                isAeroCloudPaused={isAeroCloudPaused}
                isAeroCloudConfigured={isAeroCloudConfigured}
                serverCount={paletteServers.length}
                serviceCount={getTotalServiceCount()}
            />

            {/* Portable-mode first-run notice (v3.7.8): renders only when the
                running binary detects portable.marker AND the user has not yet
                dismissed it. Hidden on installed builds and after dismissal. */}
            <PortableIsolationBanner vaultReady={props.vaultReady} />

            {/* Tab Content
                MyServersPanel stays mounted across tab switches (display:none
                when inactive) so the saved-servers list never flashes through
                the empty "Get started" state when the user comes back from
                Discover or from a connected session. DiscoverPanel still mounts
                on demand: it owns the full Add Service catalog and is heavier. */}
            <div ref={contentScrollRef} className="flex-1 min-h-0 overflow-auto p-6">
                {/* Tab: My Servers (always mounted) */}
                <div className={activeTab === 'my-servers' ? 'h-full' : 'hidden'}>
                    <MyServersPanel
                        visible={props.visible !== false && activeTab === 'my-servers'}
                        onConnect={onSavedServerConnect}
                        registerProfileConnector={props.registerProfileConnector}
                        cancellableConnect={cancellableConnect}
                        onEdit={handleEdit}
                        onQuickConnect={handleNewConnection}
                        onJumpToCategory={handleJumpToCategory}
                        lastUpdate={serversRefreshKey}
                        onOpenExportImport={openExportImport}
                        onExportProfiles={(ids) => { void openExportForProfiles(ids); }}
                        onServersChange={() => {
                            // List and account reload together (one scoped read).
                            void reloadPalette();
                        }}
                        onConnectToUrl={onConnectToUrl}
                        onOpenCrossProfile={onOpenCrossProfile}
                        onOpenMountManager={onOpenMountManager}
                        activeProfileIds={activeProfileIds}
                        onActivateSession={onActivateSession}
                        connectingProfileId={connectingProfileId}
                        onDisconnectProfile={onDisconnectProfile}
                        onOpenMtpDeviceProfile={onOpenMtpDeviceProfile}
                        onParkActiveSession={onParkActiveSession}
                    />
                </div>

                {/* Tab: Discover Services */}
                {activeTab === 'discover' && (
                    <DiscoverPanel
                        onSelectProvider={handleSelectProvider}
                        query={discoverQuery}
                        onQueryChange={setDiscoverQuery}
                    />
                )}

                {/* Keep each draft mounted until its tab closes. Switching tabs
                    must retain local form state (name, icon, Crypt choices and
                    revealed fields), as well as the params stored above. */}
                {formTabs.map(formTab => (
                    <div
                        key={formTab.id}
                        data-form-tab-id={formTab.id}
                        hidden={activeTab !== formTab.id}
                        className={activeTab === formTab.id ? 'flex-1 flex flex-col' : 'hidden'}
                        onPointerDownCapture={() => tabClose.interact(formTab.id)}
                        onClickCapture={() => tabClose.interact(formTab.id)}
                        onKeyDownCapture={() => tabClose.interact(formTab.id)}
                        onInputCapture={() => tabClose.interact(formTab.id)}
                    >
                        <ConnectionScreen
                            connectionParams={formTab.connectionParams}
                            quickConnectDirs={formTab.quickConnectDirs}
                            loading={loading}
                            active={activeTab === formTab.id}
                            draft={tabClose.draftOf(formTab.id)}
                            onConnectionParamsChange={(params) => updateFormTabParams(formTab.id, params)}
                            onQuickConnectDirsChange={(dirs) => updateFormTabDirs(formTab.id, dirs)}
                            onTabLabelChange={(name) => updateFormTabLabel(formTab.id, name)}
                            editingProfile={formTab.editingProfile}
                            onEditSessionEnd={() => setFormTabs(prev => markEditSessionEnded(prev, formTab.id))}
                            onConnect={(overrideParams) => {
                                // Pass params directly to avoid stale React state (#81).
                                // Forward the override ConnectionScreen hands us (it carries
                                // savedServerId for a linked OAuth connect) so connectToFtp can
                                // title the tab and set the local dir from the saved profile
                                // (profile = source of truth); fall back to the form-tab params.
                                onConnectionParamsChange(formTab.connectionParams);
                                onQuickConnectDirsChange(formTab.quickConnectDirs);
                                onConnect(overrideParams || formTab.connectionParams);
                                handleCloseFormTab(formTab.id);
                            }}
                            onFormSaved={() => {
                                handleCloseFormTab(formTab.id);
                                setActiveTab('my-servers');
                                onServersChanged?.();
                            }}
                            onOpenCloudPanel={onOpenCloudPanel}
                            serversRefreshKey={serversRefreshKey}
                        />
                    </div>
                ))}
            </div>

            {tabClose.asking && (
                <GuardedCloseConfirm
                    key={tabClose.asking}
                    kind={tabClose.kind}
                    canAbort={false}
                    saveState={tabClose.saveState}
                    onSave={tabClose.save}
                    onKeep={tabClose.keep}
                    onConfirm={tabClose.discard}
                />
            )}

            {/* Export/Import Dialog */}
            {showExportImport && (
                <ExportImportDialog
                    servers={paletteServers}
                    accountId={paletteAccountId}
                    initialMode={exportPreselect ? 'export' : undefined}
                    initialSelectedServerIds={exportPreselect ?? undefined}
                    onImport={async (newServers, expectedUserId, removeKeys) => {
                        // The dialog closes itself (onClose) after its result.
                        const accountBefore = accountChangeGeneration();
                        const updated = await appendImportedProfiles(newServers, expectedUserId, removeKeys);
                        // The import is a write to the profile list: any palette
                        // read still in flight started before it and must not
                        // commit over the imported list.
                        paletteReadsRef.current.invalidate();
                        // A switch meanwhile brings its own re-read: this list is the previous account's.
                        // List and account update together, in one update; an unknown
                        // account (undefined) retains the current id.
                        if (accountChangeGeneration() === accountBefore) {
                            setPaletteServers(updated);
                            if (expectedUserId !== undefined) setPaletteAccountId(expectedUserId ?? null);
                        }
                        onServersChanged?.();
                    }}
                    onProfilesStored={() => {
                        // Re-read list AND account from one scoped read (generation-
                        // gated); a failed read clears both, never a stale pair.
                        void reloadPalette();
                        onServersChanged?.();
                    }}
                    onClose={closeExportImport}
                />
            )}
        </div>
    );
}
