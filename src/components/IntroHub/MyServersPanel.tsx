import * as React from 'react';
import { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import { createPortal } from 'react-dom';
import { invoke } from '@tauri-apps/api/core';
import { countedOAuthLogin, oauthLoginKey } from '../../utils/oauthLogins';
import { savedCredentialOf, savedPasswordStaysInRust } from '../../utils/savedCredentialConnect';
import { Plus, Server as ServerIcon, Play, Edit2, Copy, Trash2, Activity, Star, PencilLine, ArrowUpRight, ArrowDownLeft, Globe, Cloud, Camera, Code, Gauge, HardDrive, LogOut, Scissors, Folder, FolderPlus, Check, UserPlus, FileKey, Download } from 'lucide-react';
import { Bucket } from '../connectionMethodIcons';
import { AeroCryptRecoveryKitModal } from '../AeroCryptRecoveryKitModal';
import { ServerProfile, ConnectionParams, isOAuthProvider, isFourSharedProvider, isNativeApiProtocol, getServerCryptOverlay } from '../../types';
import type { BackendMark, ConnectReceipt } from '../../utils/backendMark';
import { MyServersViewMode, MyServersFilterBy, FILTER_CHIPS, CatalogCategoryId } from '../../types/catalog';
import { MyServersToolbar } from './MyServersToolbar';
import { MyServersSidebar } from './MyServersSidebar';
import { ServerCard } from './ServerCard';
import { MyServersTable } from './MyServersTable';
import { MyServersTableFooter } from './MyServersTableFooter';
import { useTranslation } from '../../i18n';
import { ContextMenu, useContextMenu } from '../ContextMenu';
import type { ContextMenuItem } from '../ContextMenu';
import { loadSavedServerProfiles, readSavedServerProfilesForWrite, storeSavedServerProfiles, savedProfilesGeneration, PROFILES_CHANGED_EVENT, type ProfilesChangedDetail } from '../../utils/serverProfileStore';
import { useServersImportedReset } from './serversImportedReset';
import { useActivityLog } from '../../hooks/useActivityLog';
import { getProviderById } from '../../providers';
import { deriveProviderId, getServerSearchText, filterServersByQuery } from '../../utils/serverListFilter';
import { logger } from '../../utils/logger';
import { ConnectScope, type ProfileConnectOutcome, type RegisterProfileConnector } from '../../gui/connectScope';
import { createProfileConnector } from '../../gui/profileConnector';
import { isConnectCancelledError } from '../../utils/connectCancel';
import { ServerHealthCheck } from '../ServerHealthCheck';
import { SpeedTestDialog } from '../SpeedTestDialog';
import { AlertDialog } from '../Dialogs';
import { ProfileRelocateDialog } from '../ProfileRelocateDialog';
import { listUsers } from '../../utils/userPartitions';
import { supportsSpeedTest } from '../../utils/speedTest';
import { useProviderHealth, type HealthTarget } from '../../hooks/useProviderHealth';
import { useDeviceAttachState } from '../../hooks/useDeviceAttachState';
import { useCardLayout } from '../../hooks/useCardLayout';
import { useStorageThresholds } from '../../hooks/useStorageThresholds';
import { useMyServersDensity } from '../../hooks/useMyServersDensity';
import { useMyServersColumns } from '../../hooks/useMyServersColumns';
import { useMyServersBreakdown } from '../../hooks/useMyServersBreakdown';
import { useResponsiveColumns } from '../../hooks/useResponsiveColumns';
import { PROVIDER_HEALTH_URLS } from './discoverData';
import { mergeSavedServerProfile } from '../../utils/serverProfileStore';
import { accountChangeGeneration } from '../../utils/userPartitions';
import { matchLiveDevice } from '../../utils/mtpFingerprint';
import { keyReadFailure, notifyOAuthKeysUnavailable } from '../../utils/oauthKeysMissing';
import { loadFourSharedCredentials } from '../../utils/fourSharedCredentials';
import { loadOAuthClientCredentials, oauthCredentialProvider } from '../../utils/oauthClientCredentials';
import type { MtpDeviceInfo } from '../../types/aerofile';
import { loadFavoriteServers, saveFavoriteServers } from '../../utils/favoriteServers';
import {
    ServerGroup,
    loadServerGroups,
    saveServerGroups,
    newServerGroupId,
    pruneServerFromGroups,
    reorderServerGroups,
} from '../../utils/serverGroups';
import { InputDialog } from '../Dialogs';
import { useAeroShareEnabled } from '../../hooks/useAeroShareEnabled';
import { usePeerDriveStates, type PeerDriveState } from '../../hooks/usePeerDriveStates';
import { AeroShareDialog, type AeroShareMode } from '../AeroShare/AeroShareDialog';
import { AeroShareActivationPrompt } from '../AeroShare/AeroShareActivationPrompt';
import { SharedByMePanel } from '../AeroShare/SharedByMePanel';
import { friendCanConnect, AERO_SHARE_OPEN_EVENT, type AeroShareOpenDetail } from '../../utils/aeroShare';
import {
    copyProfileVaultSecrets,
    deleteProfileVaultSecrets,
} from '../../utils/profileVaultSecrets';
import { reorderVisibleInFull } from '../../utils/reorderByIndex';

const VIEW_MODE_KEY = 'aeroftp-intro-view-mode';
const HEALTH_SCAN_CHUNK_SIZE = 12;
const HEALTH_SCAN_CHUNK_DELAY_MS = 180;
/** Visible-list sentinel indices for the top/bottom drop zones (#453). */
const DRAG_SENTINEL_TOP = -1;
const DRAG_SENTINEL_BOTTOM = -2;

// Pre-allocated lucide-react icon elements for the right-click context menu.
// Without these constants the menu allocates a fresh JSX element per item per
// right-click. Not a hot path on its own but it stacks with the other
// per-render allocations on the My Servers screen (issue #221).
const MENU_ICON_CONNECT      = <Play size={14} />;
const MENU_ICON_DISCONNECT   = <LogOut size={14} className="text-amber-500" />;
const MENU_ICON_EDIT         = <Edit2 size={14} />;
const MENU_ICON_RENAME       = <PencilLine size={14} />;
const MENU_ICON_COPY         = <Copy size={14} />;
const MENU_ICON_MOVE_USER    = <Scissors size={14} className="text-amber-500" />;
const MENU_ICON_FAVORITE     = <Star size={14} />;
const MENU_ICON_CROSS_SRC    = <ArrowUpRight size={14} className="text-indigo-500" />;
const MENU_ICON_CROSS_DEST   = <ArrowDownLeft size={14} className="text-emerald-500" />;
const MENU_ICON_HEALTH       = <Activity size={14} />;
const MENU_ICON_SPEED        = <Gauge size={14} />;
const MENU_ICON_MOUNT        = <HardDrive size={14} />;
const MENU_ICON_DELETE       = <Trash2 size={14} />;
const MENU_ICON_GROUP        = <Folder size={14} />;
const MENU_ICON_GROUP_NEW    = <FolderPlus size={14} />;
const MENU_ICON_GROUP_CHECK  = <Check size={14} className="text-emerald-500" />;
const MENU_ICON_GROUP_BLANK  = <Folder size={14} className="opacity-40" />;
const MENU_ICON_KIT          = <FileKey size={14} className="text-emerald-500" />;
const MENU_ICON_EXPORT       = <Download size={14} />;

/** Load credential from vault with retry if store not ready */
const getCredentialWithRetry = async (account: string, maxRetries = 3, scope?: ConnectScope): Promise<string> => {
    for (let attempt = 0; attempt < maxRetries; attempt++) {
        scope?.assert();
        try {
            return await invoke<string>('get_credential', { account });
        } catch (err) {
            const errorMsg = String(err);
            if (errorMsg.includes('STORE_NOT_READY') && attempt < maxRetries - 1) {
                await new Promise(resolve => setTimeout(resolve, 200 * (attempt + 1)));
                continue;
            }
            throw err;
        }
    }
    throw new Error('Failed to get credential after retries');
};

function parseHealthEndpoint(input: string): { url: string; host: string; port?: number } | null {
    const raw = input.trim();
    if (!raw) return null;
    const candidate = /^[a-z][a-z\d+.-]*:\/\//i.test(raw) ? raw : `https://${raw}`;

    try {
        const url = new URL(candidate);
        if (!url.hostname) return null;
        const port = url.port ? Number(url.port) : undefined;
        return {
            url: `${url.protocol}//${url.host}`,
            host: url.hostname,
            port: Number.isFinite(port) ? port : undefined,
        };
    } catch {
        const authority = raw
            .replace(/^https?:\/\//i, '')
            .split(/[/?#]/)[0]
            .split('@')
            .pop();
        if (!authority) return null;
        const idx = authority.lastIndexOf(':');
        const portPart = idx >= 0 ? authority.slice(idx + 1) : '';
        const port = portPart && /^\d+$/.test(portPart) ? Number(portPart) : undefined;
        const host = port ? authority.slice(0, idx) : authority;
        if (!host) return null;
        return {
            url: `https://${authority}`,
            host,
            port: Number.isFinite(port) ? port : undefined,
        };
    }
}

function getHealthProbeInput(server: ServerProfile): string | null {
    const proto = server.protocol || 'ftp';
    // AeroShare friend: no HTTP endpoint to probe (the drive is a local
    // replica; reachability is the live sync badge, not a health dot).
    if (proto === 'peer') return null;
    // MTP device profile: attach is physical fingerprint match (useDeviceAttachState),
    // not HTTP. Never invent a probe URL from the human host label.
    if (proto === 'mtp') return null;
    const providerUrl = server.providerId ? getProviderById(server.providerId)?.healthCheckUrl : undefined;
    const protocolUrl = PROVIDER_HEALTH_URLS[proto];
    const endpoint = server.options?.endpoint;

    if (proto === 's3') {
        return endpoint || providerUrl || protocolUrl || server.host || null;
    }
    if (proto === 'azure') {
        const host = server.host?.trim();
        const accountName = (server.options?.accountName || server.username || '').trim();
        if (endpoint) return endpoint;
        if (host && (host.includes('.') || host.includes('://'))) return host;
        if (accountName) return `https://${accountName}.blob.core.windows.net`;
        if (host) return `https://${host}.blob.core.windows.net`;
        return 'https://login.microsoftonline.com';
    }
    if (proto === 'webdav') {
        return server.host || providerUrl || protocolUrl || null;
    }
    if (isOAuthProvider(proto) || isFourSharedProvider(proto)) {
        return protocolUrl || providerUrl || server.host || null;
    }
    return server.host || endpoint || providerUrl || protocolUrl || null;
}

function buildHealthTarget(server: ServerProfile): HealthTarget | null {
    const input = getHealthProbeInput(server);
    if (!input) return null;
    const parsed = parseHealthEndpoint(input);
    if (!parsed) return null;
    const port = parsed.port ?? (server.port > 0 ? server.port : undefined);
    return {
        id: server.id,
        url: parsed.url,
        protocol: server.protocol || 'ftp',
        host: parsed.host,
        port,
    };
}

function wait(ms: number) {
    return new Promise(resolve => window.setTimeout(resolve, ms));
}

interface MyServersPanelProps {
    /** False while the panel stays mounted but out of sight (another hub tab,
     *  or a session in the foreground). Default true. */
    visible?: boolean;
    registerProfileConnector?: RegisterProfileConnector;
    onConnect: (params: ConnectionParams, initialPath?: string, localInitialPath?: string, signInMark?: BackendMark, scope?: ConnectScope) => void | Promise<void | ProfileConnectOutcome>;
    /** Run a connect phase under a cancel token so Esc / "still connecting"
     *  Cancel aborts it. The OAuth / 4shared connects below dispatch their
     *  backend invokes through this so Esc cancels them like the credential
     *  providers already do (#360). Optional: when absent the invokes run
     *  bare (non-cancellable), preserving the prior behavior. */
    cancellableConnect?: <T,>(run: (connectToken: string) => Promise<T>, receipt?: ConnectReceipt) => Promise<T>;
    onEdit: (profile: ServerProfile) => void;
    onQuickConnect: () => void;
    /** Jump to Discover tab pre-filtered on a specific category. */
    onJumpToCategory?: (categoryId: CatalogCategoryId) => void;
    lastUpdate?: number;
    onOpenExportImport?: () => void;
    /** Open the encrypted .aeroftp export with these profiles already
     *  selected (context menu "Export..."), skipping the landing page. */
    onExportProfiles?: (serverIds: string[]) => void;
    onServersChange?: (count: number) => void;
    /** Open the Connect to URL modal from the My Servers toolbar. */
    onConnectToUrl?: () => void;
    /** Open the Cross-Profile Transfer modal. Pre-fills source/destination when provided. */
    onOpenCrossProfile?: (opts?: { sourceId?: string; sourcePath?: string; destId?: string; destPath?: string }) => void;
    /** Open Mount Manager from the My Servers toolbar. */
    onOpenMountManager?: () => void;
    /** Profile ids that have at least one open session in the tab strip.
     *  Drives the pulsing health indicator on cards / rows (issue #222). */
    activeProfileIds?: ReadonlySet<string>;
    /** Jump to a profile's already-open session instead of starting a parallel
     *  connect, when its card shows the pulsing "active session" dot. Lets the
     *  card's connect button flip its action (connect vs go-to session) so a
     *  still-connected account is not re-logged-in / re-prompted for 2FA.
     *  Returns true when a session was found and activated. Issue #128-C. */
    onActivateSession?: (savedServerId: string, scope?: ConnectScope) => boolean | Promise<boolean>;
    /** Saved-server profile id whose connect is in flight (incl. the post-2FA
     *  retry), so its card connect button keeps spinning. Issue #128-C. */
    connectingProfileId?: string | null;
    /** Close every open session for the given saved profile. Wired to the
     *  Disconnect context-menu entry, gated on `activeProfileIds`. #222. */
    onDisconnectProfile?: (profileId: string) => void | Promise<void>;
    /** APPENDIX-DEVICE-PROFILES Phase 3: open attached MTP device for a saved profile. */
    onOpenMtpDeviceProfile?: (device: MtpDeviceInfo, profile: ServerProfile, scope?: ConnectScope) => void | Promise<void>;
    /** Puts the live session tab aside; called right before an OAuth or
     *  4shared connect replaces the backend it runs on. */
    onParkActiveSession?: () => void;
}

const EMPTY_STATE_CATEGORIES: { id: CatalogCategoryId; labelKey: string; icon: React.ReactNode; iconColor: string }[] = [
    { id: 'protocols', labelKey: 'introHub.category.protocols', icon: <ServerIcon size={18} />, iconColor: 'text-blue-500 dark:text-blue-400' },
    { id: 'object-storage', labelKey: 'introHub.category.objectStorage', icon: <Bucket size={18} />, iconColor: 'text-orange-500 dark:text-orange-400' },
    { id: 'webdav', labelKey: 'introHub.category.webdav', icon: <Globe size={18} />, iconColor: 'text-emerald-500 dark:text-emerald-400' },
    { id: 'cloud-storage', labelKey: 'introHub.category.cloudStorage', icon: <Cloud size={18} />, iconColor: 'text-sky-500 dark:text-sky-400' },
    { id: 'media-services', labelKey: 'introHub.category.mediaServices', icon: <Camera size={18} />, iconColor: 'text-pink-500 dark:text-pink-400' },
    { id: 'developer', labelKey: 'introHub.category.developer', icon: <Code size={18} />, iconColor: 'text-gray-500 dark:text-gray-400' },
];

export function MyServersPanel({
    visible = true,
    onConnect,
    registerProfileConnector,
    cancellableConnect,
    onEdit,
    onQuickConnect,
    onJumpToCategory,
    lastUpdate,
    onOpenExportImport,
    onExportProfiles,
    onServersChange,
    onConnectToUrl,
    onOpenCrossProfile,
    onOpenMountManager,
    activeProfileIds,
    onActivateSession,
    connectingProfileId,
    onDisconnectProfile,
    onOpenMtpDeviceProfile,
    onParkActiveSession,
}: MyServersPanelProps) {
    const t = useTranslation();
    const { log: logActivity } = useActivityLog();
    // Start with an empty list: the partition-aware reconcile effect below
    // populates `servers` from the active user's vault on mount and on every
    // `lastUpdate` bump. We no longer seed from the shared localStorage
    // cache because it would leak the previous user's profiles across an
    // account switch.
    const [servers, setServers] = useState<ServerProfile[]>([]);
    const connectInFlight = useRef(false);
    const [connectingId, setConnectingId] = useState<string | null>(null);
    const [oauthConnecting, setOauthConnecting] = useState<string | null>(null);
    const [searchQuery, setSearchQuery] = useState('');
    const [activeFilter, setActiveFilter] = useState<MyServersFilterBy>(() => {
        const stored = localStorage.getItem('aeroftp_myservers_filter');
        return (stored as MyServersFilterBy) || 'all';
    });
    const [viewMode, setViewMode] = useState<MyServersViewMode>(() => {
        const stored = localStorage.getItem(VIEW_MODE_KEY);
        return (stored === 'list' ? 'list' : 'grid') as MyServersViewMode;
    });
    // Filter sidebar (replaces the wrapping chip row): collapse + left/right side
    // are persisted so the layout stays put across sessions.
    const [sidebarCollapsed, setSidebarCollapsed] = useState<boolean>(() => localStorage.getItem('aeroftp_myservers_sidebar_collapsed') === '1');
    const [sidebarSide, setSidebarSide] = useState<'left' | 'right'>(() => (localStorage.getItem('aeroftp_myservers_sidebar_side') === 'right' ? 'right' : 'left'));
    const toggleSidebarCollapsed = React.useCallback(() => {
        setSidebarCollapsed(prev => { const next = !prev; localStorage.setItem('aeroftp_myservers_sidebar_collapsed', next ? '1' : '0'); return next; });
    }, []);
    const toggleSidebarSide = React.useCallback(() => {
        setSidebarSide(prev => { const next = prev === 'left' ? 'right' : 'left'; localStorage.setItem('aeroftp_myservers_sidebar_side', next); return next; });
    }, []);
    const [credentialsMasked, setCredentialsMasked] = useState(true);
    const [hideUsername, setHideUsername] = useState<boolean>(() => {
        return localStorage.getItem('aeroftp_hide_server_username') === '1';
    });
    const toggleHideUsername = React.useCallback(() => {
        setHideUsername(prev => {
            const next = !prev;
            try { localStorage.setItem('aeroftp_hide_server_username', next ? '1' : '0'); } catch { /* noop */ }
            return next;
        });
    }, []);
    const { thresholds } = useStorageThresholds();
    const { density, setDensity } = useMyServersDensity();
    // AeroShare (experimental, default OFF). When off, every friend surface
    // (cards, Add friend, dialog) is hidden; when on, friend cards get a live
    // drive-state badge fed by usePeerDriveStates.
    const aeroShareEnabled = useAeroShareEnabled();
    const { states: peerStates, refresh: refreshPeerStates } = usePeerDriveStates(aeroShareEnabled);
    const [aeroShareDialog, setAeroShareDialog] = useState<{ mode: AeroShareMode; prefillAfid?: string; prefillAlias?: string; prefillShareFolder?: string } | null>(null);
    // Bumped after a handshake so the friend's freshly-saved profile reloads
    // (the load effect also keys on the parent `lastUpdate`).
    const [localRefresh, setLocalRefresh] = useState(0);
    // Bumped after a share is created so the "Shared by me" panel re-pulls.
    const [sharedRefresh, setSharedRefresh] = useState(0);
    const peerStateFor = useCallback((server: ServerProfile): PeerDriveState | undefined => {
        const ns = server.options?.peerNamespace;
        return ns ? peerStates.get(ns)?.state : undefined;
    }, [peerStates]);
    const [healthCheckTarget, setHealthCheckTarget] = useState<string | false>(false);
    const [speedTestTarget, setSpeedTestTarget] = useState<string | undefined | false>(false);
    // On-demand Recovery Kit viewer (native headerless AeroCrypt profiles only).
    const [recoveryKitTarget, setRecoveryKitTarget] = useState<ServerProfile | null>(null);
    const [deleteTarget, setDeleteTarget] = useState<ServerProfile | null>(null);
    // N4 (#270): cross-user copy/move. Gated on at least one OTHER account.
    const [relocateState, setRelocateState] = useState<{ profile: ServerProfile; mode: 'copy' | 'move' } | null>(null);
    const [hasOtherUsers, setHasOtherUsers] = useState(false);
    // Drag & reorder
    const [dragIdx, setDragIdx] = useState<number | null>(null);
    const [overIdx, setOverIdx] = useState<number | null>(null);
    // Favourites are PER-USER (Ehud #311): they live in the active user's
    // encrypted partition (setting scope `favorite_servers`) so the CLI reads
    // the same set and renders the ⭐ column. No localStorage seed: that store
    // is per-origin, not per-user, so it would leak one user's favourites to
    // another. We start empty and load the active user's set in the effect
    // below (issue #195; loadFavoriteServers seeds once from the legacy global
    // blob for accounts created before multi-user).
    const [favorites, setFavorites] = useState<Set<string>>(() => new Set());
    useEffect(() => {
        let cancelled = false;
        (async () => {
            try {
                const vaultFavs = await loadFavoriteServers();
                if (cancelled) return;
                setFavorites(prev => {
                    if (prev.size === vaultFavs.length && vaultFavs.every(id => prev.has(id))) {
                        return prev;
                    }
                    return new Set(vaultFavs);
                });
            } catch { /* partition unreachable: keep the current view */ }
        })();
        return () => { cancelled = true; };
        // Re-sync on every `lastUpdate` bump, not just on mount: a Convert /
        // Save-as-new in ConnectionScreen moves the ⭐ to a NEW profile id via
        // carryFavoriteServer (vault write) and then bumps lastUpdate. Without
        // this dependency the in-memory Set kept the OLD id, so the star
        // vanished from the converted row even though the quota stayed (it
        // lives on the reloaded profile). Issue #215, Ehud.
    }, [lastUpdate]);
    // Server groups (#320): the named generalisation of favourites, also
    // PER-USER (#311). Start empty and reconcile from the active user's
    // partition below; no localStorage seed (same per-origin leak reason).
    const [groups, setGroups] = useState<ServerGroup[]>([]);
    const [activeGroupId, setActiveGroupId] = useState<string | null>(() => {
        return localStorage.getItem('aeroftp_myservers_group') || null;
    });
    // Group create/rename dialog (null = closed; id null = create, id set =
    // rename). `seedServerId` (create only) drops the originating server into
    // the freshly-created group.
    const [groupDialog, setGroupDialog] = useState<{ id: string | null; name: string; seedServerId?: string } | null>(null);
    const [groupDeleteTarget, setGroupDeleteTarget] = useState<ServerGroup | null>(null);
    useEffect(() => {
        let cancelled = false;
        (async () => {
            try {
                const vaultGroups = await loadServerGroups();
                if (cancelled) return;
                setGroups(prev => {
                    if (JSON.stringify(prev) === JSON.stringify(vaultGroups)) return prev;
                    return vaultGroups;
                });
            } catch { /* partition unreachable: keep the current view */ }
        })();
        return () => { cancelled = true; };
        // Same staleness fix as favourites above: carryServerGroups moves group
        // membership to the converted profile id, so re-read on lastUpdate.
    }, [lastUpdate]);
    const persistGroups = useCallback((next: ServerGroup[]) => {
        setGroups(next);
        saveServerGroups(next).catch(() => {
            // Best-effort: groups are cosmetic, a write hiccup never blocks UI.
        });
    }, []);
    const selectGroup = useCallback((groupId: string) => {
        // Toggle: clicking the active group chip clears the narrowing.
        setActiveGroupId(prev => {
            const next = prev === groupId ? null : groupId;
            if (next) localStorage.setItem('aeroftp_myservers_group', next);
            else localStorage.removeItem('aeroftp_myservers_group');
            return next;
        });
    }, []);
    const createGroup = useCallback((name: string, seedServerId?: string) => {
        const trimmed = name.trim();
        if (!trimmed) return;
        const group: ServerGroup = {
            id: newServerGroupId(),
            name: trimmed,
            order: groups.length,
            members: seedServerId ? [seedServerId] : [],
        };
        persistGroups([...groups, group]);
    }, [groups, persistGroups]);
    const renameGroup = useCallback((id: string, name: string) => {
        const trimmed = name.trim();
        if (!trimmed) return;
        persistGroups(groups.map(g => (g.id === id ? { ...g, name: trimmed } : g)));
    }, [groups, persistGroups]);
    const deleteGroup = useCallback((id: string) => {
        persistGroups(groups.filter(g => g.id !== id));
        setActiveGroupId(prev => {
            if (prev !== id) return prev;
            localStorage.removeItem('aeroftp_myservers_group');
            return null;
        });
    }, [groups, persistGroups]);
    const reorderGroup = useCallback((groupId: string, targetIndex: number) => {
        const next = reorderServerGroups(groups, groupId, targetIndex);
        if (next !== groups) persistGroups(next);
    }, [groups, persistGroups]);
    const toggleGroupMembership = useCallback((serverId: string, groupId: string) => {
        persistGroups(groups.map(g => {
            if (g.id !== groupId) return g;
            const has = g.members.includes(serverId);
            return { ...g, members: has ? g.members.filter(m => m !== serverId) : [...g.members, serverId] };
        }));
    }, [groups, persistGroups]);
    const [renamingId, setRenamingId] = useState<string | null>(null);
    // Cross-Profile selection: ephemeral, max 2. selection[0] = source, selection[1] = destination.
    const [crossProfileSelection, setCrossProfileSelection] = useState<string[]>([]);
    const hoveredServerRef = useRef<ServerProfile | null>(null);
    const { state: contextMenuState, show: showContextMenu, hide: hideContextMenu } = useContextMenu();

    const scrollTimeout = useRef<number | null>(null);
    const scrollContainerRef = useRef<HTMLDivElement>(null);
    const healthScanRunRef = useRef(0);
    // Passive scroll listener: runs on compositor thread, no React re-renders
    useEffect(() => {
        const el = scrollContainerRef.current;
        if (!el) return;
        const onScroll = () => {
            if (!el.classList.contains('is-scrolling')) el.classList.add('is-scrolling');
            if (scrollTimeout.current) window.clearTimeout(scrollTimeout.current);
            scrollTimeout.current = window.setTimeout(() => el.classList.remove('is-scrolling'), 600);
        };
        el.addEventListener('scroll', onScroll, { passive: true });
        return () => {
            el.removeEventListener('scroll', onScroll);
            if (scrollTimeout.current) {
                window.clearTimeout(scrollTimeout.current);
                scrollTimeout.current = null;
            }
        };
    }, [viewMode]); // re-attach when container swaps between grid/list

    const showServers = useCallback((list: ServerProfile[]) => {
        const rows = list.map(s => {
            if (s.providerId) return s;
            const derived = deriveProviderId(s);
            return derived ? { ...s, providerId: derived } : s;
        });
        const serialized = JSON.stringify(rows);
        setServers(prev => {
            // Same rows can still have fresh card data (lastQuota, auth
            // badges, lastConnected). Compare the content, not only ids, or
            // detailed cards keep stale quota until a full app reload.
            try {
                if (JSON.stringify(prev) === serialized) return prev;
            } catch { /* fall through to replacing state */ }
            return rows;
        });
    }, []);

    useEffect(() => {
        // Reconcile with the active user's vault partition, which is the
        // source of truth. loadSavedServerProfiles transparently falls
        // back to the legacy `server_profiles` blob when the partition
        // store is not ready (boot timing), so a CLI-driven delete of the
        // last profile (#194) still propagates as an empty list. We no
        // longer keep a sync localStorage cache because that blob is
        // shared across users and would leak profiles across account
        // switches.
        let cancelled = false;
        (async () => {
            try {
                // A Save made while this read is in flight is newer than its
                // answer: the Save's event already showed the stored list, and
                // reopening Edit from the old one brought the old values back.
                // A read across an account switch may answer for the other
                // account; the switch's own event re-reads.
                const generationBefore = savedProfilesGeneration();
                const vaultServers = await loadSavedServerProfiles();
                if (cancelled || !Array.isArray(vaultServers)) return;
                if (savedProfilesGeneration() !== generationBefore) return;
                showServers(vaultServers);
            } catch { /* vault not ready / locked, retry on next lastUpdate bump */ }
        })();
        return () => { cancelled = true; };
    }, [lastUpdate, localRefresh, showServers]);

    useEffect(() => {
        // Show a list this window just stored at once. The re-read the same
        // event triggers takes seconds on a large vault, and an Edit opened in
        // that window got the profile as it was before the Save.
        const onProfilesChanged = (evt: Event) => {
            const stored = (evt as CustomEvent<ProfilesChangedDetail | undefined>).detail?.profiles;
            if (Array.isArray(stored)) showServers(stored);
        };
        window.addEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
        return () => window.removeEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
    }, [showServers]);

    // An import (`.aeroftp` or bridge) just stored profiles: drop any filter,
    // group or search so the new cards show immediately, without clicking "All".
    useServersImportedReset(setActiveFilter, setSearchQuery, setActiveGroupId);

    useEffect(() => {
        // N4 (#270): gate the cross-user copy/move menu entries on at least
        // one OTHER account existing. Best-effort: failure leaves them hidden.
        let cancelled = false;
        listUsers()
            .then(list => {
                if (!cancelled) setHasOtherUsers(list.filter(u => !u.isActive).length > 0);
            })
            .catch(() => {});
        return () => { cancelled = true; };
    }, [lastUpdate]);

    useEffect(() => {
        const onFilenAuthVersionUpdated = (evt: Event) => {
            const custom = evt as CustomEvent<{ profileId?: string; authVersion?: number }>;
            const profileId = custom.detail?.profileId;
            const authVersion = custom.detail?.authVersion;
            if (!profileId || typeof authVersion !== 'number') return;

            setServers(prev => prev.map(server => {
                if (server.id !== profileId || server.protocol !== 'filen') return server;
                return {
                    ...server,
                    options: {
                        ...(server.options || {}),
                        filen_auth_version: authVersion,
                    },
                };
            }));
        };

        window.addEventListener('aeroftp-filen-auth-version-updated', onFilenAuthVersionUpdated as EventListener);
        return () => {
            window.removeEventListener('aeroftp-filen-auth-version-updated', onFilenAuthVersionUpdated as EventListener);
        };
    }, []);

    // Cross-Profile Transfer needs at least 2 servers. When the list drops below
    // that (e.g. user deletes their last server), purge any stale selection so the
    // toolbar badge and selection rings don't linger pointing at deleted ids.
    useEffect(() => {
        if (servers.length < 2 && crossProfileSelection.length > 0) {
            setCrossProfileSelection([]);
        }
    }, [servers.length, crossProfileSelection.length]);

    useEffect(() => {
        localStorage.setItem(VIEW_MODE_KEY, viewMode);
    }, [viewMode]);

    // Safety net: the "peer" (AeroShare) chip is only rendered while the flag
    // is on. If the user filters by it and then disables AeroShare, the chip
    // vanishes while the filter stays active -> an empty list with no way back.
    // Snap the filter to "all" so the grid never gets stuck behind a hidden chip.
    useEffect(() => {
        if (!aeroShareEnabled && activeFilter === 'peer') {
            setActiveFilter('all');
            localStorage.setItem('aeroftp_myservers_filter', 'all');
        }
    }, [aeroShareEnabled, activeFilter]);

    // Global entry-point bridge: the Discover tile, the titlebar +friend icon
    // and File-menu item all dispatch AERO_SHARE_OPEN_EVENT instead of reaching
    // into this panel. We hold the only dialog instance (always mounted), so we
    // listen here. ALWAYS registered (not flag-gated): AeroShare is always-on at
    // launch, the entry points are visible before activation, and opening the
    // dialog is exactly what auto-activates the feature (ensureAeroShareActivated
    // fires once a friend is added or a folder is shared).
    useEffect(() => {
        const onOpen = (e: Event) => {
            const d = (e as CustomEvent<AeroShareOpenDetail>).detail;
            setAeroShareDialog({
                // A pre-filled share folder implies the share tab.
                mode: (d?.mode === 'share' || d?.prefillShareFolder) ? 'share' : 'receive',
                prefillAfid: d?.prefillAfid,
                prefillAlias: d?.prefillAlias,
                prefillShareFolder: d?.prefillShareFolder,
            });
        };
        window.addEventListener(AERO_SHARE_OPEN_EVENT, onOpen);
        return () => window.removeEventListener(AERO_SHARE_OPEN_EVENT, onOpen);
    }, []);

    const toggleFavorite = useCallback((serverId: string) => {
        setFavorites(prev => {
            const next = new Set(prev);
            if (next.has(serverId)) next.delete(serverId);
            else next.add(serverId);
            const payload = [...next];
            saveFavoriteServers(payload).catch(() => {
                // Best-effort: favourites are cosmetic, a write hiccup never
                // blocks the toggle; the in-memory Set stays consistent.
            });
            return next;
        });
    }, []);

    const handleToggleFavorite = useCallback((s: ServerProfile) => toggleFavorite(s.id), [toggleFavorite]);

    // Toggle a server in the Cross-Profile selection. Max 2: when full and a
    // new server is clicked, drop the oldest (FIFO) so the latest click always
    // becomes part of the pair.
    const toggleCrossProfileSelection = useCallback((serverId: string) => {
        setCrossProfileSelection(prev => {
            if (prev.includes(serverId)) return prev.filter(id => id !== serverId);
            if (prev.length >= 2) return [prev[1], serverId];
            return [...prev, serverId];
        });
    }, []);

    const setAsCrossProfileSource = useCallback((serverId: string) => {
        setCrossProfileSelection(prev => {
            const others = prev.filter(id => id !== serverId);
            return [serverId, ...others].slice(0, 2);
        });
    }, []);

    const setAsCrossProfileDestination = useCallback((serverId: string) => {
        setCrossProfileSelection(prev => {
            const others = prev.filter(id => id !== serverId);
            // If nothing else is selected, leave dest at index 1 by padding with
            // a sentinel-free shape: keep the array length 1 with this id at [1]
            // is awkward; simpler: make it [otherFirst, serverId] when one
            // other exists, else [serverId] (which means it becomes source).
            if (others.length === 0) return [serverId];
            return [others[0], serverId];
        });
    }, []);

    const handleSelectServer = useCallback((s: ServerProfile) => toggleCrossProfileSelection(s.id), [toggleCrossProfileSelection]);

    const handleOpenCrossProfile = useCallback(() => {
        if (!onOpenCrossProfile) return;
        onOpenCrossProfile({
            sourceId: crossProfileSelection[0],
            destId: crossProfileSelection[1],
        });
    }, [onOpenCrossProfile, crossProfileSelection]);

    const handlePanelBlankClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
        if (crossProfileSelection.length === 0) return;
        const target = e.target as HTMLElement | null;
        if (!target) return;
        if (target.closest('button, input, textarea, select, a, [role="button"], [role="menuitem"], [data-my-server-card], [data-my-servers-table]')) {
            return;
        }
        setCrossProfileSelection([]);
    }, [crossProfileSelection.length]);

    // Card layout toggle (compact ↔ detailed): read here so the toolbar
    // toggle handler below can flip it. The same hook is also consumed below
    // for the per-card health-radial gating; both readers share state via the
    // global `aeroftp-settings-changed` event.
    const cardLayout = useCardLayout();
    const tableColumns = useMyServersColumns(lastUpdate);
    const { breakdown, setBreakdown } = useMyServersBreakdown(lastUpdate);

    // Grid column count derived from the *container* width (not the viewport),
    // so it tracks the space actually available once the filter sidebar is
    // open. Clamped to 3..9: cards stay wider on a small window and never
    // stretch past 9 columns on a wide display (#: My Servers grid density).
    const [gridCols, attachGridRef] = useResponsiveColumns({ min: 3, max: 9, ideal: 210, gap: 12 });

    // Drag & reorder: works in any view (full list, search, or filter chip).
    // dragIdx/overIdx are indices into the **visible** list (`filteredServers`),
    // not the full vault array. A protocol chip used to leave realIdx gaps in
    // the full list; table drop then reordered vault slots the user was not
    // looking at, which felt like "drag does not lift" when the visible order
    // barely moved (#453 residual). Visible indices + write-back keep what you
    // see in sync with what is stored.
    //
    // In grid view drag is always allowed (no sort UI to conflict with). In
    // list/table view a stale sort persisted in localStorage would otherwise
    // permanently lock drag, even after the user switches back to grid.
    const canDrag = viewMode === 'grid' || tableColumns.sort === null;

    const maybeAutoScrollWhileDrag = useCallback((clientY: number) => {
        const el = scrollContainerRef.current;
        if (!el || dragIdx === null) return;
        const rect = el.getBoundingClientRect();
        const edge = 64;
        const step = 20;
        if (clientY < rect.top + edge) {
            el.scrollTop -= step;
        } else if (clientY > rect.bottom - edge) {
            el.scrollTop += step;
        }
    }, [dragIdx]);

    // Visible list for the native drag handlers (filteredServers is declared
    // later). The source is also pinned by id: React can re-render this table
    // during a drag when health/quota data arrives, and a render-time index can
    // then identify a different row (#453).
    const visibleListRef = useRef<ServerProfile[]>([]);
    const dragServerIdRef = useRef<string | null>(null);

    // Drag handlers used to be higher-order functions (`(idx) => (e) => ...`),
    // which produced a fresh closure per card per render and silently
    // defeated the `React.memo()` on `ServerCard` and `MyServersTableRow`.
    // They now take `(idx, e)` as a single signature, so the parent passes
    // a stable reference and the children rebind to their own row index
    // internally via `useCallback`. See issue #221.
    const handleDragStart = useCallback((idx: number, e: React.DragEvent) => {
        // A leftover text selection makes WebKitGTK start a *text* drag
        // instead of the row drag; clearing it here is what makes the first
        // attempt succeed (#453).
        try { window.getSelection()?.removeAllRanges(); } catch { /* */ }
        const fromAttr = (e.currentTarget as HTMLElement | null)?.getAttribute?.('data-server-id');
        const sourceId = fromAttr || visibleListRef.current[idx]?.id;
        if (!sourceId) {
            e.preventDefault();
            return;
        }
        dragServerIdRef.current = sourceId;
        setDragIdx(idx);
        e.dataTransfer.effectAllowed = 'move';
        e.dataTransfer.setData('text/plain', sourceId);
        // WebKitGTK often starts a text-drag (or no drag at all) unless an
        // explicit drag image is set; the first attempt then appears to do
        // nothing (#453, "multiple attempts before the profiles move").
        try {
            const node = e.currentTarget as HTMLElement;
            if (typeof e.dataTransfer.setDragImage === 'function' && node) {
                e.dataTransfer.setDragImage(node, 12, 12);
            }
        } catch { /* setDragImage is best-effort */ }
    }, []);

    // G50: `preventDefault` stays unconditional. It is what stops WebView2
    // from acting on its own default over these rows, and dropping it would
    // trade a cosmetic defect for a file opening in the window.
    //
    // What must be conditional is the cursor. `dropEffect = 'move'` used to be
    // set for every drag, including a file dragged in from the file manager,
    // so the panel promised a reorder it then discarded in `handleDrop`. The
    // condition to use is not a new one: every visual indicator in this panel
    // is already gated on `dragIdx !== null`, which only `handleDragStart`
    // sets, so an external drag never renders one. The cursor was the single
    // surface left out of that rule, and this aligns it.
    const handleDragEnter = useCallback((idx: number, e: React.DragEvent) => {
        e.preventDefault();
        e.dataTransfer.dropEffect = dragIdx === null ? 'none' : 'move';
        maybeAutoScrollWhileDrag(e.clientY);
        setOverIdx(idx);
    }, [dragIdx, maybeAutoScrollWhileDrag]);

    const handleDragOver = useCallback((idx: number, e: React.DragEvent) => {
        e.preventDefault();
        e.dataTransfer.dropEffect = dragIdx === null ? 'none' : 'move';
        maybeAutoScrollWhileDrag(e.clientY);
        setOverIdx(idx);
    }, [dragIdx, maybeAutoScrollWhileDrag]);

    const handleDrop = useCallback(async (idx: number, e: React.DragEvent) => {
        try {
            e.preventDefault();
            const visible = visibleListRef.current;
            if (visible.length === 0) { dragServerIdRef.current = null; setDragIdx(null); setOverIdx(null); return; }
            let transferredId = '';
            try { transferredId = e.dataTransfer.getData('text/plain'); } catch { /* WebKit fallback below */ }
            const sourceId = dragServerIdRef.current || transferredId;
            const fromVisible = visible.findIndex((server) => server.id === sourceId);
            if (fromVisible < 0) { dragServerIdRef.current = null; setDragIdx(null); setOverIdx(null); return; }

            // Drop ON a row inherits that row's visible index. Top/bottom sentinels
            // pin the ends of the visible list (append uses length as "after last").
            const rawTarget = idx === DRAG_SENTINEL_TOP
                ? 0
                : idx === DRAG_SENTINEL_BOTTOM
                    ? visible.length
                    : idx;
            if (fromVisible === rawTarget) { dragServerIdRef.current = null; setDragIdx(null); setOverIdx(null); return; }

            const { profiles: currentServers, userId: profilesUserId, revision: profilesRevision } = await readSavedServerProfilesForWrite();
            const updated = reorderVisibleInFull(currentServers, visible, fromVisible, rawTarget);
            if (updated.every((s, i) => s.id === currentServers[i]?.id)) {
                dragServerIdRef.current = null;
                setDragIdx(null);
                setOverIdx(null);
                return;
            }
            setServers(await storeSavedServerProfiles(updated, false, profilesUserId, profilesRevision));
        } catch (err) {
            logger.warn('Saved profile operation failed', err);
            window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                detail: { type: 'error', title: t('toast.saveFailed'), message: String(err) },
            }));
        } finally {
            dragServerIdRef.current = null;
            setDragIdx(null);
            setOverIdx(null);
        }
    }, [servers, t]);

    const handleDragEnd = useCallback(() => {
        dragServerIdRef.current = null;
        setDragIdx(null);
        setOverIdx(null);
    }, []);

    useEffect(() => {
        if (dragIdx === null) return;
        const onKeyDown = (e: KeyboardEvent) => {
            const el = scrollContainerRef.current;
            if (!el) return;
            if (e.key === 'ArrowUp') { el.scrollTop -= 48; e.preventDefault(); }
            else if (e.key === 'ArrowDown') { el.scrollTop += 48; e.preventDefault(); }
            else if (e.key === 'PageUp') { el.scrollTop -= el.clientHeight * 0.8; e.preventDefault(); }
            else if (e.key === 'PageDown') { el.scrollTop += el.clientHeight * 0.8; e.preventDefault(); }
            else if (e.key === 'Home') { el.scrollTop = 0; e.preventDefault(); }
            else if (e.key === 'End') { el.scrollTop = el.scrollHeight; e.preventDefault(); }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [dragIdx]);

    // Pre-compute lowercased search blobs keyed by server id. Without this
    // cache `getServerSearchText` (which builds a string from 5 server
    // fields) ran on every server on every keystroke, multiplying string
    // allocations and LowerCase work needlessly. Issue #221.
    const serverSearchTexts = useMemo(
        () => new Map(servers.map(s => [s.id, getServerSearchText(s)])),
        [servers],
    );

    // O(1) lookup for the cross-profile selection role of a given server.
    // Replaces a per-card `Array.indexOf` over `crossProfileSelection`.
    // Issue #221.
    const crossProfileRoleMap = useMemo((): Map<string, 'source' | 'destination'> => {
        const m = new Map<string, 'source' | 'destination'>();
        if (crossProfileSelection[0]) m.set(crossProfileSelection[0], 'source');
        if (crossProfileSelection[1]) m.set(crossProfileSelection[1], 'destination');
        return m;
    }, [crossProfileSelection]);

    const filteredServers = useMemo(() => {
        // AeroShare is experimental and OFF by default: when the flag is off,
        // friend (protocol "peer") profiles are hidden everywhere, even if a
        // partition already holds some (D-GUI-2).
        let result = aeroShareEnabled ? servers : servers.filter(s => s.protocol !== 'peer');
        if (searchQuery.trim()) {
            result = filterServersByQuery(result, searchQuery, (server) => serverSearchTexts.get(server.id) ?? '');
        }
        // A group selection (#320) takes precedence over the static filter chip:
        // the two narrowings are mutually exclusive in the UI.
        if (activeGroupId) {
            const group = groups.find(g => g.id === activeGroupId);
            const members = new Set(group?.members ?? []);
            result = result.filter(s => members.has(s.id));
        } else if (activeFilter === 'favorites') {
            result = result.filter(s => favorites.has(s.id));
        } else if (activeFilter === 'encrypted') {
            result = result.filter(s => getServerCryptOverlay(s) !== null);
        } else if (activeFilter === 'active') {
            result = result.filter(s => activeProfileIds?.has(s.id) ?? false);
        } else if (activeFilter !== 'all') {
            const chip = FILTER_CHIPS.find(c => c.id === activeFilter);
            if (chip) {
                result = result.filter(s => chip.matchFn(s.protocol || 'ftp', s.providerId));
            }
        }
        return result;
    }, [servers, searchQuery, activeFilter, activeGroupId, groups, favorites, serverSearchTexts, activeProfileIds, aeroShareEnabled]);

    // Per-group count of members that still resolve to an existing server.
    const groupCounts = useMemo(() => {
        const present = new Set(servers.map(s => s.id));
        const counts: Record<string, number> = {};
        for (const g of groups) {
            counts[g.id] = g.members.reduce((n, id) => (present.has(id) ? n + 1 : n), 0);
        }
        return counts;
    }, [groups, servers]);

    // Keep the drop handler's visible list current (filter / search / group).
    useEffect(() => {
        visibleListRef.current = filteredServers;
    }, [filteredServers]);

    // MTP device attach: fingerprint match against live list_mtp_devices.
    // Poll only when at least one saved mtp profile exists.
    const hasMtpProfiles = useMemo(
        () => servers.some(s => s.protocol === 'mtp' && !!s.deviceFingerprint?.canonical),
        [servers],
    );
    const { attachedProfileIds, refresh: refreshMtpDevices } = useDeviceAttachState(
        servers,
        hasMtpProfiles,
    );

    // Per-server reachability probe: the follow-up scan runs only while the
    // health radial is on screen, to avoid burning network on a probe nobody
    // can see. The compact / detailed layout applies to the cards alone: the
    // list shows the radial whenever its Health column is visible.
    // Scans are throttled and cached for 5 minutes by the hook.
    const { getStatus: getHealthStatus, scanItems: scanHealth } = useProviderHealth();

    const healthRadialVisible = viewMode === 'list'
        ? tableColumns.visibility.health
        : cardLayout === 'detailed';

    const healthTargets: HealthTarget[] = useMemo(() => {
        if (!healthRadialVisible) return [];
        return filteredServers
            .map(buildHealthTarget)
            .filter((target): target is HealthTarget => target !== null);
    }, [healthRadialVisible, filteredServers]);

    // Auto-scan while the radial is on screen and the visible list changes,
    // but do it in small sequential chunks. That keeps the cards responsive
    // with 50+ saved profiles and avoids one big tab-wide probe wave.
    useEffect(() => {
        if (healthTargets.length === 0) return;
        const runId = ++healthScanRunRef.current;
        let cancelled = false;
        const timer = window.setTimeout(() => {
            void (async () => {
                for (let i = 0; i < healthTargets.length; i += HEALTH_SCAN_CHUNK_SIZE) {
                    if (cancelled || healthScanRunRef.current !== runId) return;
                    await scanHealth(healthTargets.slice(i, i + HEALTH_SCAN_CHUNK_SIZE));
                    if (i + HEALTH_SCAN_CHUNK_SIZE < healthTargets.length) {
                        await wait(HEALTH_SCAN_CHUNK_DELAY_MS);
                    }
                }
            })();
        }, 600);
        return () => {
            cancelled = true;
            healthScanRunRef.current++;
            window.clearTimeout(timer);
        };
    }, [healthTargets, scanHealth]);

    // Initial batched probe: runs once when the saved-server list first
    // populates, regardless of layout, so the small reachability dot on every
    // card flips from "unknown" to a real status without waiting for the user
    // to open detailed mode. The hook caches per profile for 5 minutes; a
    // tab/layout switch reuses those entries instead of re-probing.
    const initialScanDoneRef = useRef(false);
    useEffect(() => {
        if (initialScanDoneRef.current) return;
        if (servers.length === 0) return;
        const targets = servers
            .map(buildHealthTarget)
            .filter((target): target is HealthTarget => target !== null);
        if (targets.length === 0) return;
        initialScanDoneRef.current = true;
        const timer = window.setTimeout(() => {
            void (async () => {
                for (let i = 0; i < targets.length; i += HEALTH_SCAN_CHUNK_SIZE) {
                    await scanHealth(targets.slice(i, i + HEALTH_SCAN_CHUNK_SIZE));
                    if (i + HEALTH_SCAN_CHUNK_SIZE < targets.length) {
                        await wait(HEALTH_SCAN_CHUNK_DELAY_MS);
                    }
                }
            })();
        }, 800);
        return () => window.clearTimeout(timer);
    }, [servers, scanHealth]);

    /** Re-scan a single profile. Builds the same target shape as the bulk
     *  scan (so backend probe path is identical) and forces past the cache. */
    const handleRetryHealth = useCallback((server: ServerProfile) => {
        const target = buildHealthTarget(server);
        if (!target) return;
        void scanHealth([target], true);
    }, [scanHealth]);

    // Chip counts (computed once from full server list, not filtered)
    const chipCounts = useMemo(() => {
        const counts: Record<MyServersFilterBy, number> = {
            all: servers.length,
            ftp: 0, s3: 0, webdav: 0, cloud: 0, media: 0, dev: 0, 'local-bridge': 0, mtp: 0, peer: 0, favorites: 0, encrypted: 0,
            // Open-session count: a profile-id set, not a protocol predicate.
            active: activeProfileIds?.size ?? 0,
        };
        for (const s of servers) {
            const p = s.protocol || 'ftp';
            for (const chip of FILTER_CHIPS) {
                if (chip.id === 'all' || chip.id === 'active') continue;
                if (chip.id === 'favorites') {
                    if (favorites.has(s.id)) counts.favorites++;
                } else if (chip.id === 'encrypted') {
                    if (getServerCryptOverlay(s)) counts.encrypted++;
                } else if (chip.matchFn(p, s.providerId)) {
                    counts[chip.id]++;
                }
            }
        }
        return counts;
    }, [servers, favorites, activeProfileIds]);

    // The "Active Sessions" filter only exists while at least one session is
    // open. If the last session closes (or a stale 'active' was persisted from a
    // prior run), fall back to 'all' so the list never strands on an empty,
    // unselectable filter once its sidebar row disappears.
    React.useEffect(() => {
        if (activeFilter === 'active' && (activeProfileIds?.size ?? 0) === 0) {
            setActiveFilter('all');
            localStorage.setItem('aeroftp_myservers_filter', 'all');
        }
    }, [activeFilter, activeProfileIds]);

    // Connection handler - full logic from original SavedServers.tsx
    // Handles OAuth2, 4shared OAuth1, MTP device profiles, and credential connections
    const performConnect = useCallback(async (server: ServerProfile, connectScope: ConnectScope): Promise<ProfileConnectOutcome> => {
        connectScope.assert();
        if (connectingId || connectingProfileId) return 'failed';
        const scopedCancellable = cancellableConnect ? <T,>(run: (token: string) => Promise<T>, receipt?: ConnectReceipt) =>
            cancellableConnect(token => connectScope.cancellable(
                () => invoke<void>('cancel_connection', { token }), () => run(token)), receipt) : undefined;

        // AeroShare friend (design §2 "what happens after you click"): if a
        // drive is already bound, fall through to the standard credential-based
        // connect path (peer carries no password; the binding rides in
        // options.peer*). If nothing is shared yet, open the handshake dialog
        // instead of attempting a connection.
        if (server.protocol === 'peer' && !friendCanConnect(server)) {
            setAeroShareDialog({ mode: 'receive', prefillAfid: server.host, prefillAlias: server.username });
            return 'pending_human';
        }

        // #128-C: dual-action connect button. When this card already owns an
        // open session (the pulsing "active session" dot), jump to that live
        // tab instead of starting a parallel connection, so a still-connected
        // account is never re-logged-in or re-prompted for 2FA. Falls through
        // to a normal connect when no open session is found.
        if (activeProfileIds?.has(server.id) && await connectScope.step(() => onActivateSession?.(server.id, connectScope))) {
            return 'connected';
        }

        // APPENDIX-DEVICE-PROFILES Phase 3: MTP device profile.
        // Do NOT route through provider_connect / host factory (rejects Mtp).
        // Match live device by fingerprint → mtp_open_device via App helper.
        if (server.protocol === 'mtp') {
            setConnectingId(server.id);
            try {
                if (!onOpenMtpDeviceProfile) {
                    window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                        detail: {
                            type: 'error',
                            title: t('connection.mtpNotAttachedTitle'),
                            message: t('connection.mtpNotAttached'),
                            duration: 6000,
                            important: true,
                        },
                    }));
                    return 'failed';
                }
                // Fresh list on click: bus:dev ids change across re-plug.
                const devices = await connectScope.step(() => refreshMtpDevices());
                const live = matchLiveDevice(server.deviceFingerprint?.canonical, devices);
                if (!live) {
                    window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                        detail: {
                            type: 'info',
                            title: t('connection.mtpNotAttachedTitle'),
                            message: t('connection.mtpNotAttached'),
                            duration: 6000,
                            important: true,
                        },
                    }));
                    return 'failed';
                }
                await connectScope.step(() => onOpenMtpDeviceProfile(live, server, connectScope));
                const connectedAt = new Date().toISOString();
                setServers(current => current.map(s => (
                    s.id === server.id ? { ...s, lastConnected: connectedAt } : s
                )));
                await connectScope.step(() => mergeSavedServerProfile(server.id, latest => ({
                    ...latest,
                    lastConnected: connectedAt,
                }), true));
                return 'connected';
            } catch (e) { connectScope.assert();
                if (!isConnectCancelledError(e)) logger.error('MTP device connection failed', e);
            } finally {
                setConnectingId(null);
            }
            return 'failed';
        }

        setConnectingId(server.id);

        // OAuth2 providers (Google Drive, Dropbox, OneDrive, Box, pCloud, Zoho, kDrive)
        if (server.protocol && isOAuthProvider(server.protocol)) {
            let credentials: { clientId: string; clientSecret: string } | null = null;
            let keyReadError: unknown = null;
            const credentialProvider = oauthCredentialProvider(server.protocol);
            try {
                const clientId = await connectScope.step(() => getCredentialWithRetry(`oauth_${credentialProvider}_client_id`, 3, connectScope));
                const clientSecret = await connectScope.step(() => getCredentialWithRetry(`oauth_${credentialProvider}_client_secret`, 3, connectScope));
                if (clientId && clientSecret) credentials = { clientId, clientSecret };
            } catch (e) { connectScope.assert(); keyReadError = keyReadFailure(e); }

            if (!credentials) {
                try {
                    const fallback = await connectScope.step(() => loadOAuthClientCredentials(server.protocol!, account => getCredentialWithRetry(account, 3, connectScope)));
                    if (fallback.clientId && fallback.clientSecret) {
                        credentials = fallback;
                        keyReadError = null;
                    }
                } catch (e) { connectScope.assert(); keyReadError ??= keyReadFailure(e); }
            }

            if (!credentials) {
                notifyOAuthKeysUnavailable(t, server.protocol, keyReadError);
                setConnectingId(null);
                return 'failed';
            }

            setOauthConnecting(server.id);
            try {
                const oauthProvider = server.protocol === 'googledrive' ? 'google_drive' : server.protocol;
                let region: string | undefined = server.options?.region;
                if (!region && server.protocol === 'zohoworkdrive') {
                    try { region = await connectScope.step(() => invoke<string>('get_credential', { account: `oauth_${server.protocol}_region` })); } catch { connectScope.assert(); /* default */ }
                }
                const baseParams = { provider: oauthProvider, client_id: credentials.clientId, client_secret: credentials.clientSecret, profile_id: server.id, ...(region && { region }) };

                const hasTokens = await connectScope.step(() => invoke<boolean>('oauth2_has_tokens', { provider: oauthProvider, profileId: server.id }));

                // #360: dispatch the OAuth auth + connect under a connect token
                // (when available) so Esc / "still connecting" Cancel aborts the
                // in-flight backend call, matching the credential providers.
                const doOAuthConnect = async (connectToken?: string) => {
                    const params = connectToken ? { ...baseParams, connect_token: connectToken } : baseParams;
                    if (!hasTokens) await connectScope.step(() => countedOAuthLogin(oauthLoginKey(server.protocol, server.id), () => invoke('oauth2_full_auth', { params }), connectToken));
                    try {
                        return await connectScope.step(() => invoke<{ display_name: string; account_email: string | null }>('oauth2_connect', { params }));
                    } catch (connectErr) { connectScope.assert();
                        const errMsg = connectErr instanceof Error ? connectErr.message : String(connectErr);
                        const lower = errMsg.toLowerCase();
                        if (lower.includes('token expired') || (lower.includes('token') && lower.includes('refresh')) || lower.includes('authentication failed') || (lower.includes('invalid') && lower.includes('access_token'))) {
                            await connectScope.step(() => countedOAuthLogin(oauthLoginKey(server.protocol, server.id), () => invoke('oauth2_full_auth', { params }), connectToken));
                            return await connectScope.step(() => invoke<{ display_name: string; account_email: string | null }>('oauth2_connect', { params }));
                        }
                        throw connectErr;
                    }
                };
                // The live tab is put aside before its backend goes.
                onParkActiveSession?.();
                // The sign-in's own replacement receipt, handed to the connect
                // below: a replacement another connect ends meanwhile is not
                // this sign-in's.
                const signIn: ConnectReceipt = {};
                const result = scopedCancellable
                    ? await connectScope.step(() => scopedCancellable(doOAuthConnect, signIn))
                    : await connectScope.step(() => doOAuthConnect());

                // Yandex Disk doesn't expose account_email() from the backend
                // (the username field is OAuth-config, not a profile email):
                // fall back to the Client ID so the saved profile has a stable
                // identifier the card can show (masked).
                const updatedUsername = result.account_email || server.username || credentials.clientId;
                const connectedAt = new Date().toISOString();
                const updated = servers.map(s => s.id === server.id ? { ...s, lastConnected: connectedAt, username: updatedUsername || s.username } : s);
                setServers(updated);
                await connectScope.step(() => mergeSavedServerProfile(server.id, latest => ({
                    ...latest,
                    lastConnected: connectedAt,
                    username: updatedUsername || latest.username,
                }), true));

                const outcome = await connectScope.step(() => onConnect({ server: result.display_name, username: updatedUsername, password: '', protocol: server.protocol, displayName: server.name, providerId: server.providerId, savedServerId: server.id }, server.initialPath, server.localInitialPath, signIn.mark, connectScope));
                return outcome ?? 'connected';
            } catch (e) { connectScope.assert();
                // #360: a user cancel is not a failure (cancellableConnect already
                // surfaced the calm toast); just clear the spinner below.
                if (!isConnectCancelledError(e)) logger.error('OAuth connection failed', e);
            } finally {
                setOauthConnecting(null);
                setConnectingId(null);
            }
            return 'failed';
        }

        // 4shared OAuth 1.0
        if (server.protocol && isFourSharedProvider(server.protocol)) {
            let consumerKey = '', consumerSecret = '';
            let keyReadError: unknown = null;
            try {
                consumerKey = await connectScope.step(() => getCredentialWithRetry('oauth_fourshared_client_id', 3, connectScope));
                consumerSecret = await connectScope.step(() => getCredentialWithRetry('oauth_fourshared_client_secret', 3, connectScope));
            } catch (e) { connectScope.assert(); keyReadError = keyReadFailure(e); }
            if (!consumerKey || !consumerSecret) {
                try {
                    const fallback = await connectScope.step(() => loadFourSharedCredentials());
                    if (fallback.consumerKey && fallback.consumerSecret) {
                        consumerKey = fallback.consumerKey;
                        consumerSecret = fallback.consumerSecret;
                        keyReadError = null;
                    }
                } catch (e) { connectScope.assert(); keyReadError ??= keyReadFailure(e); }
            }
            if (!consumerKey || !consumerSecret) {
                notifyOAuthKeysUnavailable(t, server.protocol, keyReadError);
                setConnectingId(null);
                return 'failed';
            }

            setOauthConnecting(server.id);
            try {
                const hasTokens = await connectScope.step(() => invoke<boolean>('fourshared_has_tokens', { profileId: server.id }));

                // #360: run the 4shared auth + connect under a connect token so
                // Esc / "still connecting" Cancel can abort the in-flight call.
                const doFourSharedConnect = async (connectToken?: string) => {
                    const params = connectToken
                        ? { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: server.id, connect_token: connectToken }
                        : { consumer_key: consumerKey, consumer_secret: consumerSecret, profile_id: server.id };
                    if (!hasTokens) await connectScope.step(() => countedOAuthLogin(oauthLoginKey(server.protocol, server.id), () => invoke('fourshared_full_auth', { params }), connectToken));
                    try {
                        return await connectScope.step(() => invoke<{ display_name: string; account_email: string | null }>('fourshared_connect', { params }));
                    } catch (error) { connectScope.assert();
                        connectScope.assert();
                        if (isConnectCancelledError(error)) throw error;
                        await connectScope.step(() => countedOAuthLogin(oauthLoginKey(server.protocol, server.id), () => invoke('fourshared_full_auth', { params }), connectToken));
                        return await connectScope.step(() => invoke<{ display_name: string; account_email: string | null }>('fourshared_connect', { params }));
                    }
                };
                // The live tab is put aside before its backend goes.
                onParkActiveSession?.();
                const signIn: ConnectReceipt = {};
                const result = scopedCancellable
                    ? await connectScope.step(() => scopedCancellable(doFourSharedConnect, signIn))
                    : await connectScope.step(() => doFourSharedConnect());

                const updatedUsername = result.account_email || server.username;
                const connectedAt = new Date().toISOString();
                const updated = servers.map(s => s.id === server.id ? { ...s, lastConnected: connectedAt, username: updatedUsername || s.username } : s);
                setServers(updated);
                await connectScope.step(() => mergeSavedServerProfile(server.id, latest => ({
                    ...latest,
                    lastConnected: connectedAt,
                    username: updatedUsername || latest.username,
                }), true));

                const outcome = await connectScope.step(() => onConnect({ server: result.display_name, username: updatedUsername, password: '', protocol: server.protocol, displayName: server.name, providerId: server.providerId, savedServerId: server.id }, server.initialPath, server.localInitialPath, signIn.mark, connectScope));
                return outcome ?? 'connected';
            } catch (e) { connectScope.assert();
                // #360: a user cancel is not a failure (calm toast already shown).
                if (!isConnectCancelledError(e)) logger.error('4shared connection failed', e);
            } finally {
                setOauthConnecting(null);
                setConnectingId(null);
            }
            return 'failed';
        }

        // Non-OAuth: standard credential-based connection
        try {
            const connectedAt = new Date().toISOString();
            const updated = servers.map(s => s.id === server.id ? { ...s, lastConnected: connectedAt } : s);
            setServers(updated);
            await connectScope.step(() => mergeSavedServerProfile(server.id, latest => ({
                ...latest,
                lastConnected: connectedAt,
            }), true));

            // Build connection params - for provider protocols, use host only (no port append)
            // Legacy-profile migration: when the registry preset for
            // this providerId reports a protocol different from what the
            // profile persisted, trust the registry. Without this,
            // legacy profiles can fail to connect because the backend
            // dispatches to the wrong provider for the saved protocol.
            // Never downgrade a native-API profile from a WebDAV registry
            // preset sharing its providerId (Koofr/OpenDrive): issue #213.
            let proto = server.protocol || 'ftp';
            if (server.providerId && !isNativeApiProtocol(server.protocol)) {
                const presetProto = getProviderById(server.providerId)?.protocol;
                if (presetProto && presetProto !== proto) {
                    proto = presetProto;
                }
            }

            // Load password from credential vault with retry, unless the
            // connect asks provider_connect for the profile's saved password
            // (`use_saved_credential`): then the page holds none.
            const passwordStaysInRust = savedPasswordStaysInRust(proto, server.providerId);
            let password = '';
            if (!passwordStaysInRust) {
                try {
                    password = await connectScope.step(() => getCredentialWithRetry(`server_${server.id}`, 3, connectScope));
                } catch { connectScope.assert(); /* not found */ }
            }
            const serverString = server.host;

            const outcome = await connectScope.step(() => onConnect({
                server: serverString,
                username: server.username,
                password,
                protocol: proto,
                port: server.port,
                displayName: server.name,
                options: server.options,
                providerId: server.providerId,
                savedServerId: server.id,
                ...savedCredentialOf(server, passwordStaysInRust),
                hasStoredSessionToken: server.hasStoredSessionToken,
            }, server.initialPath, server.localInitialPath, undefined, connectScope));

            // Best-effort Filen auth-version badge enrichment, detached on purpose.
            // filen_get_auth_version takes the provider lock, so it queues behind the
            // initial remote listing; awaiting it here would keep the connect spinner
            // alive (and block reconnection via the `connectingId` guard) for the whole
            // wait, and leave it spinning if the user disconnects mid-fetch. Firing it
            // detached lets the connect finally{} clear the spinner immediately. (#270)
            if (proto === 'filen') {
                void (async () => {
                    try {
                        const authVersion = await connectScope.step(() => invoke<number | null>('filen_get_auth_version'));
                        if (typeof authVersion === 'number') {
                            const updatedWithAuth = await connectScope.step(() => mergeSavedServerProfile(server.id, latest => ({
                                ...latest,
                                options: {
                                    ...(latest.options || {}),
                                    filen_auth_version: authVersion,
                                },
                            }), true));
                            setServers(updatedWithAuth);
                        }
                    } catch {
                        // best-effort badge enrichment only
                    }
                })();
            }
            return outcome ?? 'connected';
        } catch (e) { connectScope.assert();
            if (!isConnectCancelledError(e)) logger.error('Connection failed', e);
            return 'failed';
        } finally {
            setConnectingId(null);
        }
    }, [
        servers,
        connectingId,
        connectingProfileId,
        onConnect,
        cancellableConnect,
        t,
        activeProfileIds,
        onActivateSession,
        onOpenMtpDeviceProfile,
        onParkActiveSession,
        refreshMtpDevices,
    ]);

    // Buttons and the controller share the same lifetime-protected handler.
    const handleConnect = useCallback(async (server: ServerProfile, scope = new ConnectScope()) => {
        if (connectInFlight.current) return 'failed' as const;
        connectInFlight.current = true;
        try { return await performConnect(server, scope); }
        finally { connectInFlight.current = false; setConnectingId(null); setOauthConnecting(null); }
    }, [performConnect]);
    const latestConnect = useRef(handleConnect);
    useEffect(() => { latestConnect.current = handleConnect; });
    useEffect(() => {
        if (!registerProfileConnector) return;
        let mounted = true;
        const unregister = registerProfileConnector(createProfileConnector(
            (profile, scope) => latestConnect.current(profile, scope), () => mounted));
        return () => { mounted = false; unregister(); };
    }, [registerProfileConnector]);

    const handleDuplicate = useCallback(async (server: ServerProfile) => {
        try {
            const accountBefore = accountChangeGeneration();
            const { profiles: currentServers, userId: profilesUserId, activeUserId, ownerUnknown, revision: profilesRevision } = await readSavedServerProfilesForWrite();
            // From the list just read: the card clicked may be the previous account's.
            const source = currentServers.find(s => s.id === server.id);
            if (!source) return;
            const newId = `srv_${Date.now()}_${Math.random().toString(36).slice(2, 11)}`;
            const dup: ServerProfile = {
                ...source,
                id: newId,
                name: `${source.name} (copy)`,
                lastConnected: undefined,
                hasStoredCredential: false,
                hasStoredFilenApiKey: false,
                hasStoredSessionToken: false,
                hasStoredAeroCryptPassword: false,
                hasStoredAeroCryptSalt: false,
            };
            // The copy must land in the account the list was read under, not
            // whichever account is active when the copy runs. With the owner
            // unknown there is no account to bind it to, so the copy is
            // refused like the purge of an unsaved copy below.
            const copyAccount = profilesUserId ?? activeUserId;
            if (ownerUnknown && copyAccount === undefined) {
                throw new Error('account-unknown');
            }
            const copiedSecrets = await copyProfileVaultSecrets(source.id, newId, source.protocol, copyAccount);
            dup.hasStoredCredential = copiedSecrets.server;
            dup.hasStoredFilenApiKey = copiedSecrets.filen_api_key;
            dup.hasStoredSessionToken = copiedSecrets.aws_session_token;
            dup.hasStoredAeroCryptPassword = copiedSecrets.aerocrypt_overlay_pw;
            dup.hasStoredAeroCryptSalt = copiedSecrets.aerocrypt_overlay_salt;
            // Append the copy at the tail, consistent with add/import. The list has
            // no id/order sort (array position IS the order), so prepending made
            // the copy jump to the top.
            const updated = [...currentServers, dup];
            let stored: ServerProfile[];
            try {
                stored = await storeSavedServerProfiles(updated, false, profilesUserId, profilesRevision);
            } catch (err) {
                // The copy was not listed, so its secrets have no profile: they are
                // removed from the account they were copied in, even after a switch.
                // With the owner unknown the active-account fallback could hit
                // another account, so the cleanup is refused instead.
                const cleanup = ownerUnknown && profilesUserId === undefined
                    ? Promise.resolve({ failed: ['account-unknown'] as string[] }).then(({ failed }) => {
                        if (failed.length > 0) logger.warn('Secrets of the unsaved copy could not be removed', failed);
                    })
                    : deleteProfileVaultSecrets(newId, source.protocol, profilesUserId ?? activeUserId)
                        .then(({ failed }) => {
                            if (failed.length > 0) logger.warn('Secrets of the unsaved copy could not be removed', failed);
                        });
                await cleanup.catch(e => logger.warn('Secrets of the unsaved copy could not be removed', e));
                throw err;
            }
            // A switch meanwhile brings its own re-read: this list is the previous account's.
            if (accountChangeGeneration() !== accountBefore) return;
            setServers(stored);
            // The name the copy was stored with: " (1)" when another holds it.
            const copy = stored.find(s => s.id === dup.id) ?? dup;
            // Log the same two entries as an edit that overlaps an existing profile,
            // so the duplicate action is traceable: a "potential duplicate" warning
            // (the copy shares the source's endpoint+username) then a confirmation.
            // The profile ids, never the storage key: it can carry digits read
            // from a query of the host, which may be a credential.
            logActivity(
                'PROFILE_DUPLICATE',
                `Duplicate profile detected: "${copy.name}" overlaps with "${source.name}"`,
                'success',
                `profileId=${copy.id} duplicateOf=${source.id}`,
            );
            logActivity(
                'PROFILE_SAVE',
                `Profile duplicated: "${source.name}" → "${copy.name}"`,
                'success',
                `profileId=${copy.id}`,
            );
        } catch (err) {
            logger.warn('Saved profile operation failed', err);
            window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                detail: { type: 'error', title: t('toast.saveFailed'), message: String(err) },
            }));
        }
    }, [servers, logActivity, t]);

    const handleDelete = useCallback((server: ServerProfile) => {
        setDeleteTarget(server);
    }, []);

    const handleRenameStart = useCallback((server: ServerProfile) => {
        setRenamingId(server.id);
    }, []);

    const handleRenameSubmit = useCallback(async (server: ServerProfile, newName: string) => {
        try {
            const trimmed = newName.trim();
            if (trimmed && trimmed !== server.name) {
                const { profiles: currentServers, userId: profilesUserId, revision: profilesRevision } = await readSavedServerProfilesForWrite();
                const updated = currentServers.map(s => s.id === server.id ? { ...s, name: trimmed } : s);
                setServers(await storeSavedServerProfiles(updated, false, profilesUserId, profilesRevision));
            }
            setRenamingId(null);
        } catch (err) {
            logger.warn('Saved profile operation failed', err);
            window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                detail: { type: 'error', title: t('toast.saveFailed'), message: String(err) },
            }));
        }
    }, [servers, t]);

    const handleRenameCancel = useCallback(() => {
        setRenamingId(null);
    }, []);

    const handleHoverChange = useCallback((server: ServerProfile | null) => {
        hoveredServerRef.current = server;
    }, []);

    // F2 hotkey: rename hovered server (skip if renaming or focus is in an input/textarea)
    useEffect(() => {
        const onKeyDown = (e: KeyboardEvent) => {
            if (e.key !== 'F2') return;
            if (renamingId) return;
            const target = e.target as HTMLElement | null;
            const tag = target?.tagName?.toLowerCase();
            if (tag === 'input' || tag === 'textarea' || target?.isContentEditable) return;
            const hovered = hoveredServerRef.current;
            if (!hovered) return;
            e.preventDefault();
            setRenamingId(hovered.id);
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [renamingId]);

    // Esc: clear active narrowing on the My Servers grid (search query + filter chip).
    // Mirrors the v3.6.6 Esc gesture that clears file selections in AeroFile panels.
    // Skipped when an input/textarea is focused so native Esc-to-clear behavior wins.
    useEffect(() => {
        const onKeyDown = (e: KeyboardEvent) => {
            if (e.key !== 'Escape') return;
            const target = e.target as HTMLElement | null;
            const tag = target?.tagName?.toLowerCase();
            if (tag === 'input' || tag === 'textarea' || target?.isContentEditable) return;
            if (renamingId) return;
            if (deleteTarget || healthCheckTarget !== false || speedTestTarget !== false) return;
            const hasNarrowing = searchQuery !== '' || activeFilter !== 'all' || activeGroupId !== null;
            const hasCrossProfileSelection = crossProfileSelection.length > 0;
            if (!hasNarrowing && !hasCrossProfileSelection) return;
            e.preventDefault();
            if (hasCrossProfileSelection) setCrossProfileSelection([]);
            if (searchQuery) setSearchQuery('');
            if (activeGroupId !== null) {
                setActiveGroupId(null);
                localStorage.removeItem('aeroftp_myservers_group');
            }
            if (activeFilter !== 'all') {
                setActiveFilter('all');
                localStorage.setItem('aeroftp_myservers_filter', 'all');
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [searchQuery, activeFilter, activeGroupId, crossProfileSelection.length, renamingId, deleteTarget, healthCheckTarget, speedTestTarget]);

    const confirmDelete = useCallback(async () => {
        try {
            if (!deleteTarget) return;
            const { profiles: currentServers, userId: profilesUserId, activeUserId, ownerUnknown, revision: profilesRevision } = await readSavedServerProfilesForWrite();
            const updated = currentServers.filter(s => s.id !== deleteTarget.id);
            setServers(await storeSavedServerProfiles(updated, false, profilesUserId, profilesRevision));
            // The profile is gone either way; secrets the purge could not
            // remove stay in the vault under its id, and the user is told.
            const secretsLeft = (detail: unknown) => {
                logger.warn('Secrets of the deleted profile could not be removed', detail);
                window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                    detail: {
                        type: 'warning',
                        title: t('introHub.profileSecretsNotRemoved'),
                        important: true,
                    },
                }));
            };
            // With the owner unknown the active-account fallback could purge
            // another account's secrets, so the purge is refused and the
            // residue is reported like any other purge failure.
            const purge = ownerUnknown && profilesUserId === undefined
                ? Promise.reject(new Error('account-unknown'))
                : deleteProfileVaultSecrets(deleteTarget.id, deleteTarget.protocol, profilesUserId ?? activeUserId);
            purge
                .then(({ failed, protonSessionEndsAtUnlockOf: account }) => {
                    if (failed.length > 0) secretsLeft(failed);
                    if (!account) return;
                    window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                        detail: {
                            type: 'info',
                            title: t('introHub.protonSessionEndsAtUnlock'),
                            important: true,
                        },
                    }));
                })
                .catch(secretsLeft);
            // Drop the deleted profile from any group it belonged to (#320).
            pruneServerFromGroups(deleteTarget.id).catch(() => {});
            setGroups(prev => prev.map(g => (
                g.members.includes(deleteTarget.id)
                    ? { ...g, members: g.members.filter(m => m !== deleteTarget.id) }
                    : g
            )));
            onServersChange?.(updated.length);
            setDeleteTarget(null);
        } catch (err) {
            logger.warn('Saved profile operation failed', err);
            window.dispatchEvent(new CustomEvent('aeroftp-toast', {
                detail: { type: 'error', title: t('toast.saveFailed'), message: String(err) },
            }));
        }
    }, [deleteTarget, servers, onServersChange, t]);

    const handleOpenMount = useCallback(async (server: ServerProfile) => {
        try {
            type Row = { config: { id: string; profile: string }; status: { state: string } };
            type Resp = { storage_mode: string; mounts: Row[] };
            const data = await invoke<Resp>('mount_list');
            let row = data.mounts.find(r => r.config.profile === server.name);
            if (!row) {
                const mountpoint = await invoke<string>('mount_suggest_path', { profile: server.name });
                const created = await invoke<{ id: string }>('mount_save_config', {
                    config: {
                        id: '',
                        name: server.name,
                        profile: server.name,
                        remote_path: server.initialPath || '/',
                        mountpoint,
                        read_only: false,
                        cache_ttl: 30,
                        allow_other: false,
                        auto_start: false,
                        created_at: '',
                    },
                });
                row = { config: { id: created.id, profile: server.name }, status: { state: 'stopped' } };
            }
            await invoke('mount_open_quick', { id: row.config.id });
        } catch (e) {
            alert(String(e));
        }
    }, []);

    const handleContextMenu = useCallback((e: React.MouseEvent, server: ServerProfile) => {
        const isFav = favorites.has(server.id);
        const hasActiveSession = activeProfileIds?.has(server.id) ?? false;
        const items: ContextMenuItem[] = [
            { label: t('common.connect'), icon: MENU_ICON_CONNECT, action: () => handleConnect(server) },
        ];
        if (hasActiveSession && onDisconnectProfile) {
            // Issue #222: Disconnect entry surfaces only when at least one
            // session is open for this saved profile, so the menu mirrors
            // the actual connection state instead of showing a no-op entry.
            items.push({
                label: t('common.disconnect'),
                icon: MENU_ICON_DISCONNECT,
                action: () => { void onDisconnectProfile(server.id); },
            });
        }
        items.push(
            { label: t('common.edit'), icon: MENU_ICON_EDIT, action: () => onEdit(server) },
            { label: t('introHub.renameWithHotkey'), icon: MENU_ICON_RENAME, action: () => handleRenameStart(server) },
            { label: t('common.copy'), icon: MENU_ICON_COPY, action: () => handleDuplicate(server) },
            { label: isFav ? t('introHub.removeFavorite') : t('introHub.addFavorite'), icon: MENU_ICON_FAVORITE, action: () => toggleFavorite(server.id) },
        );
        if (onExportProfiles) {
            items.push({ label: t('introHub.exportProfile'), icon: MENU_ICON_EXPORT, action: () => onExportProfiles([server.id]) });
        }
        // "Add to group" submenu (#320): toggle membership in each existing
        // group, plus a New group… entry that seeds the group with this server.
        const groupChildren: ContextMenuItem[] = groups.map((g) => {
            const inGroup = g.members.includes(server.id);
            return {
                label: g.name,
                icon: inGroup ? MENU_ICON_GROUP_CHECK : MENU_ICON_GROUP_BLANK,
                action: () => toggleGroupMembership(server.id, g.id),
            };
        });
        groupChildren.push({
            label: t('introHub.group.newGroupEllipsis'),
            icon: MENU_ICON_GROUP_NEW,
            action: () => setGroupDialog({ id: null, name: '', seedServerId: server.id }),
            divider: groups.length > 0,
        });
        // Store the seed server on the create dialog when launched from here.
        items.push({
            label: t('introHub.group.addToGroup'),
            icon: MENU_ICON_GROUP,
            action: () => { /* parent row: hover opens the submenu */ },
            children: groupChildren,
        });
        if (hasOtherUsers) {
            items.push(
                { label: t('savedServers.copyToUser'), icon: MENU_ICON_COPY, action: () => setRelocateState({ profile: server, mode: 'copy' }), divider: true },
                { label: t('savedServers.moveToUser'), icon: MENU_ICON_MOVE_USER, action: () => setRelocateState({ profile: server, mode: 'move' }) },
            );
        }
        if (onOpenCrossProfile && servers.length > 1) {
            items.push({
                label: t('introHub.setAsCrossProfileSource'),
                icon: MENU_ICON_CROSS_SRC,
                action: () => setAsCrossProfileSource(server.id),
                divider: true,
            });
            items.push({
                label: t('introHub.setAsCrossProfileDestination'),
                icon: MENU_ICON_CROSS_DEST,
                action: () => setAsCrossProfileDestination(server.id),
            });
        }
        // Native headerless AeroCrypt profiles: view/save the OPTIONAL recovery
        // kit any time (public config only, no secrets), without connecting.
        if (server.aeroCryptOverlay?.enabled && server.aeroCryptOverlay?.kind === 'aerocrypt') {
            items.push({
                label: t('aerocryptNative.showKit'),
                icon: MENU_ICON_KIT,
                action: () => setRecoveryKitTarget(server),
                divider: true,
            });
        }
        items.push(
            { label: t('healthCheck.title'), icon: MENU_ICON_HEALTH, action: () => setHealthCheckTarget(server.id), divider: true },
            {
                label: t('speedTest.title'),
                icon: MENU_ICON_SPEED,
                action: () => setSpeedTestTarget(server.id),
                disabled: !supportsSpeedTest(server),
            },
            { label: t('mountManager.openMountAction'), icon: MENU_ICON_MOUNT, action: () => handleOpenMount(server) },
            { label: t('common.delete'), icon: MENU_ICON_DELETE, action: () => handleDelete(server), danger: true },
        );
        showContextMenu(e, items);
    }, [t, handleConnect, onEdit, handleDuplicate, handleDelete, handleRenameStart, toggleFavorite, favorites, showContextMenu, onOpenCrossProfile, setAsCrossProfileSource, setAsCrossProfileDestination, servers.length, handleOpenMount, activeProfileIds, onDisconnectProfile, hasOtherUsers, groups, toggleGroupMembership, onExportProfiles]);

    // Right-click a group chip: rename / delete the group itself.
    const handleGroupContextMenu = useCallback((e: React.MouseEvent, groupId: string) => {
        const group = groups.find(g => g.id === groupId);
        if (!group) return;
        // A group can still list ids of deleted profiles (see groupCounts):
        // export only the members that resolve, and offer nothing to export
        // when none do, instead of opening an export with nothing selected.
        const present = new Set(servers.map(s => s.id));
        const exportableMembers = group.members.filter(id => present.has(id));
        showContextMenu(e, [
            { label: t('introHub.group.rename'), icon: MENU_ICON_RENAME, action: () => setGroupDialog({ id: group.id, name: group.name }) },
            ...(onExportProfiles ? [{
                label: t('introHub.group.export'),
                icon: MENU_ICON_EXPORT,
                action: () => onExportProfiles(exportableMembers),
                disabled: exportableMembers.length === 0,
            }] : []),
            { label: t('introHub.group.delete'), icon: MENU_ICON_DELETE, action: () => setGroupDeleteTarget(group), danger: true },
        ]);
    }, [t, groups, servers, showContextMenu, onExportProfiles]);

    const handleStaticFilter = (f: MyServersFilterBy) => {
        setActiveFilter(f);
        localStorage.setItem('aeroftp_myservers_filter', f);
        // Selecting a static filter clears any active group narrowing.
        setActiveGroupId(null);
        localStorage.removeItem('aeroftp_myservers_group');
    };
    // Filter sidebar (search + Quick/Protocols/Groups). Hidden on the pristine
    // onboarding screen (no servers) where it would only show zeros.
    // The whole My Servers tab sits inside IntroHub's `p-6` content box. Left
    // as a plain flex child, the sidebar's divider was inset by that 24px frame
    // on every side, so it neither reached the top/bottom of the card nor sat
    // flush against its edge. Bleed it back through the padding (negative top
    // margin + a matching height overshoot, and a negative inline-start margin)
    // so the divider spans the full height and the sidebar reads as card chrome.
    const sidebarBleed = `-mt-6 ${sidebarSide === 'left' ? '-ml-6' : '-mr-6'}`;
    const sidebarEl = servers.length > 0 ? (
        <div className={`flex shrink-0 ${sidebarBleed}`} style={{ height: 'calc(100% + 3rem)' }}>
        <MyServersSidebar
            collapsed={sidebarCollapsed}
            onToggleCollapsed={toggleSidebarCollapsed}
            side={sidebarSide}
            onToggleSide={toggleSidebarSide}
            searchQuery={searchQuery}
            onSearchChange={setSearchQuery}
            activeFilter={activeFilter}
            activeGroupId={activeGroupId}
            onFilterChange={handleStaticFilter}
            chipCounts={chipCounts}
            groups={groups}
            groupCounts={groupCounts}
            onGroupSelect={selectGroup}
            onGroupContextMenu={handleGroupContextMenu}
            onGroupReorder={reorderGroup}
            onNewGroup={() => setGroupDialog({ id: null, name: '' })}
            aeroShareEnabled={aeroShareEnabled}
        />
        </div>
    ) : null;

    return (
        <div className="h-full flex flex-row" onClick={handlePanelBlankClick}>
            {sidebarSide === 'left' && sidebarEl}
            {/* The sidebar bleeds flush to the card edge on its side, so the
                content gets a matching pl-6/pr-6 there to mirror IntroHub's p-6
                frame on the opposite side, keeping the grid gutters symmetric. */}
            <div className={`flex-1 flex flex-col min-w-0 ${servers.length > 0 ? (sidebarSide === 'left' ? 'pl-6' : 'pr-6') : ''}`}>
            <MyServersToolbar
                viewMode={viewMode}
                onViewModeChange={setViewMode}
                credentialsMasked={credentialsMasked}
                onToggleMask={() => setCredentialsMasked(prev => !prev)}
                hideUsername={hideUsername}
                onToggleHideUsername={toggleHideUsername}
                serverCount={servers.length}
                filteredCount={filteredServers.length}
                onOpenExportImport={onOpenExportImport}
                onHealthCheck={() => setHealthCheckTarget('all')}
                onSpeedTest={() => setSpeedTestTarget(undefined)}
                onConnectToUrl={onConnectToUrl}
                onOpenCrossProfile={onOpenCrossProfile && servers.length > 1 ? handleOpenCrossProfile : undefined}
                onOpenMountManager={onOpenMountManager}
                crossProfileSelectionCount={crossProfileSelection.length}
                listDensity={density}
                onToggleListDensity={() => setDensity(density === 'compact' ? 'comfortable' : 'compact')}
                onAddFriend={() => setAeroShareDialog({ mode: 'receive' })}
                aeroShareEnabled={aeroShareEnabled}
            />

            {/* Only under the AeroShare filter (not "All"): the shared-folder
                list is part of the AeroShare world, and showing it on every tab
                is too invasive. */}
            <SharedByMePanel
                enabled={aeroShareEnabled && activeFilter === 'peer'}
                onShareFolder={() => setAeroShareDialog({ mode: 'share' })}
                refreshKey={sharedRefresh}
            />

            {filteredServers.length === 0 ? (
                <div className="flex-1 flex flex-col items-center justify-center py-10 px-4">
                    {servers.length === 0 ? (
                        <div className="w-full max-w-2xl flex flex-col items-center text-center">
                            <ServerIcon size={48} className="text-gray-300 dark:text-gray-600 mb-4" />
                            <h2 className="text-xl font-semibold text-gray-800 dark:text-gray-100 mb-1">
                                {t('introHub.getStarted')}
                            </h2>
                            <p className="text-sm text-gray-500 dark:text-gray-400 mb-6">
                                {t('introHub.noServersHint')}
                            </p>
                            <div className="flex items-center gap-2 mb-8">
                                <button
                                    onClick={onQuickConnect}
                                    className="flex items-center gap-2 px-5 py-2.5 bg-blue-600 hover:bg-blue-500 text-white rounded-lg text-sm font-semibold shadow-sm transition-colors"
                                >
                                    <Plus size={18} />
                                    {t('introHub.addFirstServer')}
                                </button>
                                <button
                                    onClick={() => setAeroShareDialog({ mode: 'receive' })}
                                    className="flex items-center gap-2 px-5 py-2.5 bg-violet-600 hover:bg-violet-500 text-white rounded-lg text-sm font-semibold shadow-sm transition-colors"
                                >
                                    <UserPlus size={18} />
                                    {t('aeroShare.addFriend')}
                                </button>
                            </div>

                            {onJumpToCategory && (
                                <>
                                    <div className="w-full flex items-center gap-3 mb-4">
                                        <div className="flex-1 h-px bg-gray-200 dark:bg-gray-700" />
                                        <span className="text-xs uppercase tracking-wider text-gray-400 dark:text-gray-500 font-medium">
                                            {t('introHub.browseCategory')}
                                        </span>
                                        <div className="flex-1 h-px bg-gray-200 dark:bg-gray-700" />
                                    </div>
                                    <div className="grid grid-cols-2 sm:grid-cols-3 gap-2.5 w-full">
                                        {EMPTY_STATE_CATEGORIES.map((cat) => (
                                            <button
                                                key={cat.id}
                                                onClick={() => onJumpToCategory(cat.id)}
                                                className="flex items-center gap-2.5 px-3.5 py-2.5 bg-white dark:bg-gray-800 hover:bg-blue-50 dark:hover:bg-blue-900/20 border border-gray-200 dark:border-gray-700 hover:border-blue-300 dark:hover:border-blue-500/50 rounded-lg text-sm text-left transition-colors"
                                            >
                                                <span className={`shrink-0 ${cat.iconColor}`}>{cat.icon}</span>
                                                <span className="text-gray-700 dark:text-gray-200 font-medium truncate">
                                                    {t(cat.labelKey)}
                                                </span>
                                            </button>
                                        ))}
                                    </div>
                                </>
                            )}
                        </div>
                    ) : (
                        <div className="text-center">
                            <ServerIcon size={48} className="text-gray-300 dark:text-gray-600 mb-4 mx-auto" />
                            <p className="text-gray-500 dark:text-gray-400 mb-1">{t('introHub.noResults')}</p>
                            <p className="text-sm text-gray-400 dark:text-gray-500">
                                {t('introHub.noResultsHint', { query: searchQuery })}
                            </p>
                        </div>
                    )}
                </div>
            ) : viewMode === 'grid' ? (
                <div
                    ref={scrollContainerRef}
                    className="flex-1 overflow-y-auto custom-scroll-area"
                    style={{ willChange: 'scroll-position', transform: 'translateZ(0)' }}
                    onWheelCapture={(e) => {
                        if (dragIdx === null) return;
                        const el = scrollContainerRef.current;
                        if (!el) return;
                        el.scrollTop += e.deltaY;
                        e.preventDefault();
                    }}
                >
                    <div
                        ref={attachGridRef}
                        className="grid gap-3 p-1"
                        style={{ contain: 'layout style', gridTemplateColumns: `repeat(${gridCols}, minmax(0, 1fr))` }}
                    >
                        {canDrag && (
                            <div
                                className={`col-span-full h-6 rounded-md border-2 border-dashed transition-colors ${dragIdx !== null && overIdx === DRAG_SENTINEL_TOP ? 'border-blue-500 bg-blue-100/60 dark:bg-blue-900/30' : 'border-transparent'}`}
                                onDragEnter={(e) => handleDragEnter(DRAG_SENTINEL_TOP, e)}
                                onDragOver={(e) => handleDragOver(DRAG_SENTINEL_TOP, e)}
                                onDrop={(e) => handleDrop(DRAG_SENTINEL_TOP, e)}
                            />
                        )}
                        {filteredServers.map((server, visIdx) => {
                            // Visible index into filteredServers: drag/drop reorders
                            // what the user sees, then writes back into the vault
                            // (#453 residual with a protocol chip active).
                            const selectionRole = crossProfileRoleMap.get(server.id) ?? null;
                            // Always read the cached status: in detailed layout it
                            // drives the 16px radial; in compact it powers the small
                            // overlay dot on the icon (T-HEALTH-CIRCLES).
                            const health = getHealthStatus(server.id);
                            return (
                                <ServerCard
                                    key={server.id}
                                    server={server}
                                    isConnecting={connectingId === server.id || oauthConnecting === server.id || connectingProfileId === server.id}
                                    credentialsMasked={credentialsMasked}
                                    hideUsername={hideUsername}
                                    isFavorite={favorites.has(server.id)}
                                    onConnect={handleConnect}
                                    onEdit={onEdit}
                                    onDuplicate={handleDuplicate}
                                    onDelete={handleDelete}
                                    onToggleFavorite={handleToggleFavorite}
                                    onContextMenu={handleContextMenu}
                                    onHoverChange={handleHoverChange}
                                    isRenaming={renamingId === server.id}
                                    onRenameSubmit={handleRenameSubmit}
                                    onRenameCancel={handleRenameCancel}
                                    onRenameStart={handleRenameStart}
                                    isDraggable={canDrag}
                                    isDragging={dragIdx === visIdx}
                                    isDragTarget={overIdx === visIdx && dragIdx !== null && dragIdx !== visIdx}
                                    dragIndex={visIdx}
                                    onDragStart={canDrag ? handleDragStart : undefined}
                                    onDragEnter={canDrag ? handleDragEnter : undefined}
                                    onDragOver={canDrag ? handleDragOver : undefined}
                                    onDrop={canDrag ? handleDrop : undefined}
                                    onDragEnd={canDrag ? handleDragEnd : undefined}
                                    selectionRole={selectionRole}
                                    onSelect={servers.length > 1 ? handleSelectServer : undefined}
                                    healthStatus={health?.status}
                                    healthLatencyMs={health?.latencyMs}
                                    onRetryHealth={cardLayout === 'detailed' ? handleRetryHealth : undefined}
                                    thresholds={thresholds}
                                    hasActiveSession={activeProfileIds?.has(server.id) ?? false}
                                    deviceAttached={server.protocol === 'mtp' ? attachedProfileIds.has(server.id) : undefined}
                                    peerState={peerStateFor(server)}
                                />
                            );
                        })}
                        {canDrag && (
                            <div
                                className={`col-span-full h-6 rounded-md border-2 border-dashed transition-colors ${dragIdx !== null && overIdx === DRAG_SENTINEL_BOTTOM ? 'border-blue-500 bg-blue-100/60 dark:bg-blue-900/30' : 'border-transparent'}`}
                                onDragEnter={(e) => handleDragEnter(DRAG_SENTINEL_BOTTOM, e)}
                                onDragOver={(e) => handleDragOver(DRAG_SENTINEL_BOTTOM, e)}
                                onDrop={(e) => handleDrop(DRAG_SENTINEL_BOTTOM, e)}
                            />
                        )}
                    </div>
                </div>
            ) : (
                <div className="flex-1 flex flex-col bg-white dark:bg-gray-800 rounded-lg border border-gray-200 dark:border-gray-700 overflow-hidden">
                    <div
                        ref={scrollContainerRef}
                        className="flex-1 overflow-auto custom-scroll-area"
                        onWheelCapture={(e) => {
                            if (dragIdx === null) return;
                            const el = scrollContainerRef.current;
                            if (!el) return;
                            el.scrollTop += e.deltaY;
                            e.preventDefault();
                        }}
                    >
                    {canDrag && (
                        <div
                            className={`mx-2 mt-2 h-5 rounded-md border-2 border-dashed transition-colors ${dragIdx !== null && overIdx === DRAG_SENTINEL_TOP ? 'border-blue-500 bg-blue-100/60 dark:bg-blue-900/30' : 'border-transparent'}`}
                            onDragEnter={(e) => handleDragEnter(DRAG_SENTINEL_TOP, e)}
                            onDragOver={(e) => handleDragOver(DRAG_SENTINEL_TOP, e)}
                            onDrop={(e) => handleDrop(DRAG_SENTINEL_TOP, e)}
                        />
                    )}
                    <MyServersTable
                        servers={filteredServers}
                        allServers={servers}
                        columns={tableColumns}
                        breakdown={breakdown}
                        favorites={favorites}
                        connectingId={connectingId}
                        connectingProfileId={connectingProfileId}
                        oauthConnecting={oauthConnecting}
                        credentialsMasked={credentialsMasked}
                        hideUsername={hideUsername}
                        onConnect={handleConnect}
                        onEdit={onEdit}
                        onDuplicate={handleDuplicate}
                        onDelete={handleDelete}
                        onToggleFavorite={handleToggleFavorite}
                        onContextMenu={handleContextMenu}
                        onHoverChange={handleHoverChange}
                        renamingId={renamingId}
                        onRenameSubmit={handleRenameSubmit}
                        onRenameCancel={handleRenameCancel}
                        onRenameStart={handleRenameStart}
                        canDrag={canDrag}
                        dragIdx={dragIdx}
                        overIdx={overIdx}
                        onDragStart={handleDragStart}
                        onDragEnter={handleDragEnter}
                        onDragOver={handleDragOver}
                        onDrop={handleDrop}
                        onDragEnd={handleDragEnd}
                        crossProfileSelection={crossProfileSelection}
                        onSelect={handleSelectServer}
                        getHealthStatus={getHealthStatus}
                        onRetryHealth={handleRetryHealth}
                        thresholds={thresholds}
                        density={density}
                        activeProfileIds={activeProfileIds}
                        attachedProfileIds={attachedProfileIds}
                        getPeerState={peerStateFor}
                    />
                    {canDrag && (
                        <div
                            className={`mx-2 mb-2 h-5 rounded-md border-2 border-dashed transition-colors ${dragIdx !== null && overIdx === DRAG_SENTINEL_BOTTOM ? 'border-blue-500 bg-blue-100/60 dark:bg-blue-900/30' : 'border-transparent'}`}
                            onDragEnter={(e) => handleDragEnter(DRAG_SENTINEL_BOTTOM, e)}
                            onDragOver={(e) => handleDragOver(DRAG_SENTINEL_BOTTOM, e)}
                            onDrop={(e) => handleDrop(DRAG_SENTINEL_BOTTOM, e)}
                        />
                    )}
                    </div>
                    <MyServersTableFooter
                        servers={filteredServers}
                        breakdown={breakdown}
                        onBreakdownChange={setBreakdown}
                    />
                </div>
            )}
            </div>
            {sidebarSide === 'right' && sidebarEl}

            {/* Context Menu */}
            {contextMenuState.visible && (
                <ContextMenu
                    x={contextMenuState.x}
                    y={contextMenuState.y}
                    items={contextMenuState.items}
                    onClose={hideContextMenu}
                />
            )}

            {/* Health Check Modal */}
            {healthCheckTarget && (
                <ServerHealthCheck
                    servers={servers}
                    onClose={() => setHealthCheckTarget(false)}
                    singleServerId={healthCheckTarget !== 'all' ? healthCheckTarget : undefined}
                />
            )}
            {speedTestTarget !== false && (
                <SpeedTestDialog
                    servers={servers}
                    initialServerId={speedTestTarget || undefined}
                    onClose={() => setSpeedTestTarget(false)}
                    active={visible}
                />
            )}
            {recoveryKitTarget && (
                <AeroCryptRecoveryKitModal
                    profileId={recoveryKitTarget.id}
                    profileName={recoveryKitTarget.name}
                    onClose={() => setRecoveryKitTarget(null)}
                />
            )}
            {deleteTarget && (
                <AlertDialog
                    title={t('common.delete')}
                    message={t('introHub.confirmDeleteServer').replace('{name}', deleteTarget.name || deleteTarget.host)}
                    type="warning"
                    onClose={() => setDeleteTarget(null)}
                    actionLabel={t('common.delete')}
                    onAction={confirmDelete}
                    actionIcon={<Trash2 size={14} />}
                />
            )}
            {relocateState && (
                <ProfileRelocateDialog
                    mode={relocateState.mode}
                    profile={relocateState.profile}
                    onClose={() => setRelocateState(null)}
                    onDone={({ moved }) => {
                        // A Move deleted the source row from the active vault
                        // partition; drop it from local state to match.
                        if (moved) {
                            setServers(prev => prev.filter(s => s.id !== relocateState.profile.id));
                        }
                    }}
                />
            )}
            {groupDialog && (
                <InputDialog
                    title={groupDialog.id ? t('introHub.group.renameTitle') : t('introHub.group.newTitle')}
                    defaultValue={groupDialog.name}
                    placeholder={t('introHub.group.namePlaceholder')}
                    onCancel={() => setGroupDialog(null)}
                    onConfirm={(value: string) => {
                        if (value.trim()) {
                            if (groupDialog.id) renameGroup(groupDialog.id, value);
                            else createGroup(value, groupDialog.seedServerId);
                        }
                        setGroupDialog(null);
                    }}
                />
            )}
            {groupDeleteTarget && (
                <AlertDialog
                    title={t('introHub.group.delete')}
                    message={t('introHub.group.confirmDelete').replace('{name}', groupDeleteTarget.name)}
                    type="warning"
                    onClose={() => setGroupDeleteTarget(null)}
                    actionLabel={t('introHub.group.delete')}
                    onAction={() => { deleteGroup(groupDeleteTarget.id); setGroupDeleteTarget(null); }}
                    actionIcon={<Trash2 size={14} />}
                />
            )}
            {/* Portaled to <body>: this panel is kept mounted but display:none
                when another IntroHub tab is active, and a display:none ancestor
                hides even a position:fixed child. Entry points (Discover tile,
                titlebar icon, File menu) fire from other tabs, so the dialog
                must escape this subtree to actually show. */}
            {aeroShareDialog && createPortal(
                <AeroShareDialog
                    initialMode={aeroShareDialog.mode}
                    prefillAfid={aeroShareDialog.prefillAfid}
                    prefillAlias={aeroShareDialog.prefillAlias}
                    prefillShareFolder={aeroShareDialog.prefillShareFolder}
                    onFriendSaved={() => { setLocalRefresh(n => n + 1); refreshPeerStates(); setSharedRefresh(n => n + 1); }}
                    onConnectFriend={(profile) => { void handleConnect(profile); }}
                    onClose={() => setAeroShareDialog(null)}
                />,
                document.body,
            )}
            {/* One-time receiver opt-in/opt-out prompt, shown the first time
                AeroShare auto-activates. Self-gated (listens for the event). */}
            <AeroShareActivationPrompt />
        </div>
    );
}
