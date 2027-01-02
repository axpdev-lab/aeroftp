// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { describe, expect, it, vi } from 'vitest';
import { quotaView, withQuotaAnswer, type QuotaFigure } from './quotaView';
import { shouldPersistUsedScan } from './usedScanPersist';
import { usedScanRoot } from './protonPaths';
import { connectEndpoint, liveProfileScanRoot, providerRootsAtInitialPath, sameEndpoint, scanCaptureAfterReconnect, scanCaptureOf, type ScanCapture } from './legacyStartFolder';
import { profileHoldsAccount, profileOwnsConnection, quotaScanRoot, quotaTabOf, resolveQuotaOwner, scanMeasuresProfileStart } from './quotaOwner';
import { ConnectScope } from '../gui/connectScope';
import { effectiveManualCap, isFourSharedProvider, isOAuthProvider, isSshProtocol, resolveEffectiveQuota, usesProviderApi } from '../types';
import { isConnectCancelledError } from './connectCancel';
import { probeAliveArgs } from './probeAliveArgs';

// Execute the actual App closures without mounting Monaco/Tauri. Only their
// surrounding component is omitted; no lifecycle implementation is copied here.
// Each slice runs from one `const` declaration to the next one, never to a
// comment, so rewording a comment cannot move a boundary.
function closure(name: string, next: string) {
  const start = app.indexOf(`\n  const ${name} =`);
  const end = app.indexOf(`\n  const ${next} =`, start + 1);
  if (start < 0 || end < 0) throw new Error(`Missing App closure boundary: ${name} .. ${next}`);
  return app.slice(start, end);
}
const { code: executable } = await transformWithOxc(
  closure('fetchStorageQuota', 'scanUsedStorage')
  + closure('scanUsedStorage', 'cancelUsedStorageScan')
  + closure('handleQuotaAfterTransfer', 'keepAliveTick'),
  'quota-lifecycle.ts',
);
// The real tab switch: the slice runs from `switchSession` to the next const, so
// nothing of its body is copied into this test.
const { code: switchExecutable } = await transformWithOxc(
  closure('switchSession', 'activateSavedSession'),
  'switch-session.ts',
);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

type Quota = { used: number; total: number; free: number } | null;
type ScanResult = { used: number; file_count: number; dir_count: number;
  truncated: boolean; cancelled: boolean; method: string };
const completeScan: ScanResult = { used: 123, file_count: 1, dir_count: 0,
  truncated: false, cancelled: false, method: 'bfs' };

type Mode = 'empty quota' | 'usable quota' | 'no quota API' | 'InfiniCloud';
function fixture(mode: Mode, options: {
  holdFirstProfileRead?: boolean;
  scan?: () => Promise<ScanResult>;
  listen?: () => Promise<() => void>;
  /** Queue functional updates until `flush`, as React may until it renders. */
  deferUpdates?: boolean;
  /** The saved profile's protocol and initial folder (default WebDAV at /A). */
  protocol?: string;
  initialPath?: string;
  /** An S3 preset that reports usage on request (Tigris), as `s3PresetReportsUsage` says. */
  reportsUsage?: boolean;
  /** `provider_storage_info` rejects, as it does for a key that cannot read the stats. */
  storageInfoFails?: boolean;
  /** The message `provider_storage_info` rejects with instead of the default one. */
  storageInfoError?: string;
  /** `infinicloud_quota` rejects. */
  infinicloudFails?: boolean;
  /** The manual total saved on the profile. */
  manualTotalBytes?: number;
  /** Whether the profile opted in to the first scan (default true). */
  autoScan?: boolean;
  /** The figure the saved profile already holds from an earlier scan. */
  lastQuota?: { used: number; total: number; usedSource: string };
  /** The saved profile's preset, account name, server URL and crypt binding. */
  providerId?: string;
  username?: string;
  host?: string;
  cryptBound?: boolean;
  /** The saved `dav` answer and port, and the port the live connection opened. */
  davFolder?: 'present' | 'absent';
  port?: number;
  livePort?: number;
  /** The tab the render shows: the fixture's own, or the second one. */
  activeId?: 'session-A' | 'session-B';
  /** The tab list a render holds, when a test moves tabs through a real switch. */
  sessions?: Array<{ id: string; remotePath: string; connectionParams: unknown; scanCapture: ScanCapture | null }>;
} = {}) {
  const holdFirstProfileRead = options.holdFirstProfileRead ?? true;
  let profilesRequested!: () => void;
  const profilesReady = new Promise<void>(resolve => { profilesRequested = resolve; });
  let release!: (value: unknown[]) => void;
  const profilesPending = new Promise<unknown[]>(resolve => { release = resolve; });
  const protocol = options.protocol ?? 'webdav';
  const profile = { id: 'A', protocol, initialPath: options.initialPath ?? '/A',
    providerId: options.providerId, username: options.username, host: options.host,
    aeroCryptOverlay: options.cryptBound ? { enabled: true, kind: 'rclone-crypt' } : undefined,
    jianguoyunDavFolder: options.davFolder, port: options.port,
    options: { autoScanUsedOnConnect: options.autoScan ?? true, manualTotalBytes: options.manualTotalBytes }, lastQuota: options.lastQuota };
  const params = { protocol, savedServerId: 'A', username: options.username,
    ...(options.livePort === undefined ? {} : { server: options.host, port: options.livePort }),
    providerId: mode === 'InfiniCloud' ? 'infinicloud' : options.providerId,
    options: { ...profile.options, apiKey: 'fixture', infinicloudNode: 'fixture' } };
  // React closures belong to render A; changing the backend does not magically
  // update their captured session values. Only the refs are shared.
  let backend: string | null = 'A';
  const commands: Array<{ command: string; backend: string | null }> = [];
  const scanArgs: unknown[] = [];
  const invoke = vi.fn(async (command: string, args?: unknown) => {
    commands.push({ command, backend });
    if (command === 'provider_scan_used') scanArgs.push(args);
    if (command === 'provider_storage_info') {
      if (options.storageInfoError) throw options.storageInfoError;
      if (options.storageInfoFails) throw 'Failed to get storage info: Permission denied: HTTP 403';
      return mode === 'usable quota' ? { used: 5, total: 100, free: 95 } : { used: 0, total: 0, free: 0 };
    }
    if (command === 'infinicloud_quota' && options.infinicloudFails) throw 'InfiniCloud quota: HTTP 503';
    if (command === 'infinicloud_quota') return { used: 5, total: 100, available: 95 };
    if (command === 'provider_scan_used') return options.scan ? options.scan() : completeScan;
    throw new Error(`Unexpected command: ${command}`);
  });
  const persist = vi.fn(async (..._args: unknown[]) => {});
  const mergeProfile = vi.fn(async (..._args: unknown[]) => {});
  // A real state cell, so a functional update sees what the previous one left.
  const quota: { current: Quota } = { current: null };
  const queued: Array<(prev: Quota) => Quota> = [];
  const display = vi.fn((next: Quota | ((prev: Quota) => Quota)) => {
    if (options.deferUpdates) {
      queued.push(typeof next === 'function' ? next : () => next);
      return;
    }
    quota.current = typeof next === 'function' ? next(quota.current) : next;
  });
  const flush = () => { while (queued.length) quota.current = queued.shift()!(quota.current); };
  const profiles = holdFirstProfileRead
    ? vi.fn().mockImplementationOnce(() => { profilesRequested(); return profilesPending; })
      .mockResolvedValue([profile])
    : vi.fn().mockResolvedValue([profile]);
  const version = { current: 0 };
  const connection = { current: 0 };
  const activityLog = { log: vi.fn(() => 'log'), updateEntry: vi.fn() };
  const notify = { info: vi.fn(), success: vi.fn(), error: vi.fn() };
  // The active tab: the scan reads the capture its own connect made.
  const session = { id: 'session-A', remotePath: '/A', connectionParams: params, scanCapture: null as ScanCapture | null };
  // A second tab of the same profile, listed first so a scan that reads the
  // first tab of the list instead of the active one is caught.
  const other = { id: 'session-B', remotePath: '/B', connectionParams: params, scanCapture: null as ScanCapture | null };
  const context = {
    fetchBucketEncryption: vi.fn(), quotaVersionRef: version, quotaConnectionRef: connection,
    sessions: options.sessions ?? [other, session], activeSessionId: options.activeId ?? 'session-A',
    connectionParams: params, liveConnectionParams: params, invoke, loadSavedServerProfiles: profiles,
    resolveLiveProfile: () => profile, persistQuotaToProfile: persist,
    connectionSupportsStorageQuota: () => mode !== 'no quota API',
    s3PresetReportsUsage: () => options.reportsUsage ?? false,
    effectiveManualCap, resolveEffectiveQuota,
    isMegaCmdQuotaProfile: () => false, setStorageQuota: display,
    scanInFlightRef: { current: false }, usedScanStatus: null, storageQuota: null,
    currentRemotePath: '/A', resolveUsernameTemplate: (path: string) => path,
    liveProfileScanRoot, sameEndpoint, connectEndpoint,
    quotaTabOf, resolveQuotaOwner, quotaScanRoot, scanMeasuresProfileStart, profileOwnsConnection, profileHoldsAccount,
    setUsedScanStatus: vi.fn(),
    notify, activityLog,
    t: (key: string) => key, formatBytes: String, shouldPersistUsedScan, usedScanRoot,
    usedScanBoundKey: () => null, listen: vi.fn(options.listen ?? (async () => vi.fn())),
    console: { warn: vi.fn() },
    quotaRefreshTimer: { current: null as number | null }, window: { setTimeout: vi.fn(), clearTimeout: vi.fn() },
    mergeSavedServerProfile: mergeProfile, setServersRefreshKey: vi.fn(),
    // The slice for the after-transfer handler runs up to the next const and so
    // takes in the effect that follows it: it is declared, never run.
    useEffect: vi.fn(), isConnected: false,
  };
  const runtime = new Function(...Object.keys(context),
    executable + '\nreturn { fetchQuota: fetchStorageQuota, scan: scanUsedStorage, afterTransfer: handleQuotaAfterTransfer };')(...Object.values(context)) as {
    fetchQuota: (protocol: string) => Promise<void>;
    scan: () => Promise<void>;
    afterTransfer: (info: { direction: string; bytes: number }) => void;
  };
  return { runtime, invoke, commands, scanArgs, params, session, other, persist, mergeProfile, display, quota, flush, profiles, profilesReady, version, connection,
    activityLog, notify,
    release: () => release([profile]),
    // A switch or a disconnect changes the connection; both also invalidate
    // any in-flight display update, exactly as App does.
    invalidate: (kind: 'switch' | 'disconnect') => {
      backend = kind === 'switch' ? 'B' : null;
      version.current++;
      connection.current++;
    },
  };
}

const settle = () => new Promise<void>(resolve => setTimeout(resolve, 0));
const scanWrites = (persist: { mock: { calls: unknown[][] } }) =>
  persist.mock.calls.filter(([, write]) => (write as { usedSource?: string }).usedSource === 'scan')
    .map(([id, write]) => [id, write]);
const cancelledLabel = (log: { updateEntry: { mock: { calls: unknown[][] } } }) =>
  log.updateEntry.mock.calls.filter(([, update]) => (update as { message?: string }).message === 'transfer.cancelled');

type SwitchTab = {
  id: string; serverName: string; status: string; remotePath: string; localPath: string;
  remoteFiles: unknown[]; localFiles: unknown[]; connectionParams: unknown; scanCapture: ScanCapture | null;
};

/**
 * The real `switchSession` of App over a real, updatable tab list. Every free
 * name it reads resolves through `scope`: the pure helpers are the real ones,
 * the backend and the React setters are recording fakes. A name not listed in
 * `explicit` is a no-op spy (a setter, a ref, a log call); if a run throws a
 * TypeError naming one, add it to `explicit` with the value the closure needs.
 */
function switchHarness(tabs: SwitchTab[], activeId: string | null, options: {
  hostKeyAccepted?: boolean; connectError?: Error; listedPath?: string;
} = {}) {
  const state = { sessions: tabs, activeSessionId: activeId };
  const invoked: string[] = [];
  const connects: string[] = [];
  const activeWrites: Array<string | null> = [];
  const quotaReads: Array<{ protocol?: string; lifecycle?: { tab?: { capture: ScanCapture | null; currentPath: string | null } } }> = [];
  const replaced = { current: 0 };
  const phase = { current: 0 };
  const hostKey = vi.fn(async (..._args: unknown[]) => options.hostKeyAccepted ?? true);
  const spies = new Map<string, unknown>();
  const run = new Function('scope', `with (scope) {\n${switchExecutable}\nreturn switchSession;\n}`) as
    (scope: object) => (id: string) => Promise<boolean>;
  const switchTo = (id: string) => {
    const explicit: Record<string, unknown> = {
      sessions: state.sessions, activeSessionId: state.activeSessionId, showRemotePanel: true,
      remoteFiles: [], localFiles: [], currentRemotePath: '/A', currentLocalPath: '/local',
      isSyncNavigation: false, syncBasePaths: null, aeroVaultOverlaySession: null, showHiddenFiles: false,
      ConnectScope, isSshProtocol, isOAuthProvider, isFourSharedProvider, usesProviderApi, probeAliveArgs,
      providerRootsAtInitialPath, scanCaptureAfterReconnect, quotaTabOf, isConnectCancelledError,
      isListingCancelled: (error: unknown) => String(error).includes('LISTING_CANCELLED'),
      normalizeProviderConnectionParams: (params: unknown) => params,
      acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: hostKey,
      backendTeardownsRef: { current: 0 }, backendReplacementSeqRef: replaced,
      remoteConnectPhaseVersionRef: phase, remoteConnectPhaseRef: { current: false },
      supersedeOlderConnects: async () => {},
      withRemoteListSpinner: (fn: () => Promise<unknown>) => fn(),
      listingReason: () => undefined,
      humanLog: { logRaw: () => 'log', updateEntry: () => {} },
      activityLog: { log: () => 'log', updateEntry: () => {} },
      t: (key: string) => key,
      logger: { debug: () => {}, warn: () => {}, error: () => {} },
      setSessions: (update: SwitchTab[] | ((prev: SwitchTab[]) => SwitchTab[])) => {
        state.sessions = typeof update === 'function' ? update(state.sessions) : update;
      },
      setActiveSessionId: (next: string | null) => { activeWrites.push(next); state.activeSessionId = next; },
      invoke: async (command: string) => {
        invoked.push(command);
        if (command === 'provider_probe_alive') return false;
        if (command === 'provider_list_files' || command === 'provider_change_dir') {
          return { files: [], current_path: options.listedPath ?? '/other' };
        }
        if (command === 'get_local_files') return [];
        return undefined;
      },
      runConnect: async (command: string, _params: unknown, _scope: unknown, receipt: { mark?: { replacements: number } }) => {
        connects.push(command);
        if (options.connectError) throw options.connectError;
        replaced.current++;
        receipt.mark = { replacements: replaced.current };
      },
      buildProviderParams: async (params: unknown) => ({ effectiveParams: params, providerParams: { protocol: 'sftp' } }),
      fetchStorageQuota: (protocol?: string, _params?: unknown, lifecycle?: { tab?: { capture: ScanCapture | null; currentPath: string | null } }) => {
        quotaReads.push({ protocol, lifecycle });
      },
    };
    const scope = new Proxy({}, {
      has: (_target, key) => typeof key === 'string' && (key in explicit || !(key in globalThis)),
      get: (_target, key) => {
        if (typeof key !== 'string') return undefined; // Symbol.unscopables
        if (key in explicit) return explicit[key];
        if (!spies.has(key)) spies.set(key, vi.fn());
        return spies.get(key);
      },
    });
    return run(scope)(id);
  };
  return { state, switchTo, hostKey, invoked, connects, activeWrites, quotaReads };
}

const modes: Mode[] = ['empty quota', 'usable quota', 'no quota API', 'InfiniCloud'];
describe.each(modes)('App quota lifecycle: %s', mode => {
  it.each(['switch', 'disconnect'] as const)('discards the suspended profile continuation after %s', async kind => {
    const f = fixture(mode);
    const pending = f.runtime.fetchQuota('webdav');
    // Let the quota response reach the deliberately suspended profile read.
    await f.profilesReady;
    expect(f.profiles).toHaveBeenCalledTimes(1);
    f.invalidate(kind);
    f.display.mockClear(); // Discard UI updates made while A was still current.
    const invalidatedVersion = f.version.current;
    f.release();
    await pending;
    // Drain the real, fire-and-forget scan closure as well (on the old code).
    await settle();
    expect(f.commands.filter(c => c.command === 'provider_scan_used'),
      `commands=${JSON.stringify(f.commands)}; writes=${JSON.stringify(f.persist.mock.calls)}`).toEqual([]);
    expect(f.persist).not.toHaveBeenCalled();
    expect(f.display).not.toHaveBeenCalled();
    expect(f.version.current).toBe(invalidatedVersion);
  });

  it('keeps the current session refresh and its opted-in scan working', async () => {
    const f = fixture(mode);
    const pending = f.runtime.fetchQuota('webdav');
    f.release();
    await pending;
    await settle();
    const scans = f.commands.filter(c => c.command === 'provider_scan_used');
    expect(scans).toEqual(mode === 'InfiniCloud' ? [] : [{ command: 'provider_scan_used', backend: 'A' }]);
    expect(f.persist).toHaveBeenCalledWith('A', expect.objectContaining({
      used: mode === 'InfiniCloud' ? 5 : 123,
    }), expect.any(Function));
  });
});

describe('App used-storage scan lifecycle', () => {
  // #960 review M2: the debounced refresh after an upload bumps the display
  // version, and used to make a scan that finished afterwards unsaved and
  // labelled "cancelled".
  it('persists a scan that finishes after an ordinary quota refresh', async () => {
    const scan = deferred<ScanResult>();
    const f = fixture('usable quota', { holdFirstProfileRead: false, scan: () => scan.promise });
    const running = f.runtime.scan();
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
    await f.runtime.fetchQuota('webdav');
    scan.resolve(completeScan);
    await running;
    expect(scanWrites(f.persist)).toEqual([['A', expect.objectContaining({ used: 123, fileCount: 1 })]]);
    expect(cancelledLabel(f.activityLog)).toEqual([]);
    expect(f.activityLog.updateEntry).toHaveBeenCalledWith('log',
      expect.objectContaining({ status: 'success', message: 'statusBar.usedScanDone' }));
    // The refresh owns the StatusBar: the display stays what it set.
    expect(f.quota.current).toEqual({ used: 5, total: 100, free: 95 });
  });

  // #1712: the scan reads the folder the live connection opened, captured at
  // connect, not the `dav` answer the saved profile carries now - another
  // writer may have recorded `present` after this connection opened `/`.
  it('scans the folder the connection opened when the saved answer changed after connect', async () => {
    const f = fixture('usable quota', {
      holdFirstProfileRead: false,
      protocol: 'webdav',
      providerId: 'jianguoyun',
      username: 'u',
      host: 'https://dav.jianguoyun.com',
      livePort: 443,
      initialPath: '/dav/',
      // The stored answer now says `present`: without a capture the scan
      // recomputes `/dav/`.
      davFolder: 'present',
    });
    await f.runtime.scan();
    expect(f.scanArgs).toEqual([{ path: '/dav/' }]);
    // The connection opened `/` (the answer was `absent` then): the newer
    // `present` must not move the scan off the folder it opened.
    f.session.scanCapture = scanCaptureOf(f.params, '/');
    await f.runtime.scan();
    expect(f.scanArgs[1]).toEqual({ path: '/' });
    // A reconnect recaptures: the tab's capture now names the folder it opened.
    f.session.scanCapture = scanCaptureOf(f.params, '/dav/');
    await f.runtime.scan();
    expect(f.scanArgs[2]).toEqual({ path: '/dav/' });
  });

  it('scans the folder the active tab opened when two tabs share one profile (review on #1712, M12)', async () => {
    for (const davFolder of ['present', 'absent'] as const) {
      const f = fixture('usable quota', {
        holdFirstProfileRead: false, protocol: 'webdav', providerId: 'jianguoyun', username: 'u',
        host: 'https://dav.jianguoyun.com', livePort: 443, initialPath: '/dav/', davFolder,
      });
      // Tab 1 connects profile A at /reports and keeps its capture; tab 2,
      // a Quick Connect of the same profile, opens /other afterwards. The
      // scan reads the capture of the tab the render shows, never another
      // tab's.
      const tab1 = scanCaptureOf(f.params, '/reports');
      const tab2 = scanCaptureOf(f.params, '/other');
      f.session.scanCapture = tab2;
      await f.runtime.scan();
      expect(f.scanArgs[f.scanArgs.length - 1]).toEqual({ path: '/other' });
      // A refused switch runs through the real switchSession in the
      // describe below (CR13 #6); here the render only changes tab.
      // Back on tab 1: its own folder, whatever the saved answer says now.
      f.session.scanCapture = tab1;
      await f.runtime.scan();
      expect(f.scanArgs[f.scanArgs.length - 1]).toEqual({ path: '/reports' });
      f.session.scanCapture = tab2;
      await f.runtime.scan();
      expect(f.scanArgs[f.scanArgs.length - 1]).toEqual({ path: '/other' });
    }
  });

  // #1712 review: state-only control. Two tabs of one profile hold different
  // captures and the scan reads the one of the tab the render shows, twice,
  // while a render that shows the other tab reads the other. It runs no switch
  // and pins no refusal: the refusal before the backend is replaced, and the
  // failure after it, run through the real switchSession in the describe below.
  it('scans the capture of the tab the render shows when two tabs of one profile hold different captures', async () => {
    const options = {
      holdFirstProfileRead: false, protocol: 'webdav', providerId: 'jianguoyun', username: 'u',
      host: 'https://dav.jianguoyun.com', livePort: 443, initialPath: '/dav/', davFolder: 'present',
    } as const;
    const refused = fixture('usable quota', options);
    const tab1 = scanCaptureOf(refused.params, '/reports');
    const tab2 = scanCaptureOf(refused.params, '/other');
    refused.other.scanCapture = tab1;
    refused.session.scanCapture = tab2;
    await refused.runtime.scan();
    await refused.runtime.scan();
    expect(refused.scanArgs).toEqual([{ path: '/other' }, { path: '/other' }]);
    // The refusal installed nothing on either tab.
    expect(refused.session.scanCapture).toBe(tab2);
    expect(refused.other.scanCapture).toBe(tab1);
    // Control: a switch that went through shows tab 1 and scans its folder.
    const switched = fixture('usable quota', { ...options, activeId: 'session-B' });
    switched.other.scanCapture = scanCaptureOf(switched.params, '/reports');
    switched.session.scanCapture = scanCaptureOf(switched.params, '/other');
    await switched.runtime.scan();
    expect(switched.scanArgs).toEqual([{ path: '/reports' }]);
  });

  // CR13 #6. switchSession has no "busy" refusal before the backend is
  // replaced. The real refusal before it is the SSH host key one (nothing of
  // the current tab changes); after the target is activated a failure leaves
  // nothing active (leaveNothingActive), never the old tab. Both run through
  // the real closure over a real tab list; the scan is the real scan closure
  // of the render that follows.
  describe('through the real switchSession (two tabs of one SFTP profile)', () => {
    const profile = {
      holdFirstProfileRead: false, protocol: 'sftp', username: 'u', host: 'sftp.example.test',
      livePort: 22, initialPath: '/A',
    } as const;
    const twoTabs = () => {
      const base = fixture('usable quota', profile);
      const tab = (id: string, remotePath: string): SwitchTab => ({
        id, serverName: id, status: 'connected', remotePath, localPath: `/local/${id}`,
        remoteFiles: [], localFiles: [], connectionParams: base.params,
        scanCapture: scanCaptureOf(base.params, remotePath),
      });
      const tabA = tab('session-A', '/reports');
      const tabB = tab('session-B', '/other');
      return { tabA, tabB, captureA: tabA.scanCapture, captureB: tabB.scanCapture, tabs: [tabA, tabB] };
    };
    // The scan the render showing `state` runs, as the StatusBar action does.
    const scanOf = async (state: { sessions: SwitchTab[]; activeSessionId: string | null }) => {
      const f = fixture('usable quota', { ...profile, sessions: state.sessions, activeId: state.activeSessionId as 'session-A' | 'session-B' });
      await f.runtime.scan();
      return f.scanArgs;
    };

    it('keeps tab A, both captures and the scan of A when the switch is refused before the backend is touched, then scans B after a switch that goes through', async () => {
      const { tabA, tabB, captureA, captureB, tabs } = twoTabs();
      const refused = switchHarness(tabs, 'session-A', { hostKeyAccepted: false });
      expect(await refused.switchTo('session-B')).toBe(false);
      expect(refused.hostKey).toHaveBeenCalledTimes(1);
      expect(refused.state.activeSessionId).toBe('session-A');
      expect(refused.activeWrites).toEqual([]);
      expect(refused.invoked).toEqual([]);
      expect(refused.connects).toEqual([]);
      expect(refused.quotaReads).toEqual([]);
      // Nothing was written to any tab: the very same array and objects.
      expect(refused.state.sessions).toBe(tabs);
      expect(refused.state.sessions[0]).toBe(tabA);
      expect(refused.state.sessions[1]).toBe(tabB);
      expect(tabA.scanCapture).toBe(captureA);
      expect(tabB.scanCapture).toBe(captureB);
      expect(await scanOf(refused.state)).toEqual([{ path: '/reports' }]);

      // The same switch with the key accepted goes through to B.
      const switched = switchHarness(refused.state.sessions, refused.state.activeSessionId, { hostKeyAccepted: true, listedPath: '/other' });
      expect(await switched.switchTo('session-B')).toBe(true);
      expect(switched.state.activeSessionId).toBe('session-B');
      expect(switched.activeWrites).toEqual(['session-B']);
      expect(switched.connects).toEqual(['provider_connect']);
      const after = (id: string) => switched.state.sessions.find(s => s.id === id)!;
      expect(after('session-A').scanCapture).toBe(captureA);
      expect(after('session-B').scanCapture).toBe(captureB);
      expect(switched.quotaReads).toHaveLength(1);
      expect(switched.quotaReads[0].lifecycle?.tab?.capture).toBe(captureB);
      expect(await scanOf(switched.state)).toEqual([{ path: '/other' }]);
    });

    it('leaves nothing active and both captures untouched when the reconnect fails after the target was activated', async () => {
      const { tabA, tabB, captureA, captureB, tabs } = twoTabs();
      const failing = switchHarness(tabs, 'session-A', { connectError: new Error('connect refused') });
      expect(await failing.switchTo('session-B')).toBe(false);
      expect(failing.connects).toEqual(['provider_connect']);
      expect(failing.activeWrites).toEqual(['session-B', null]);
      expect(failing.state.activeSessionId).toBeNull();
      expect(failing.state.sessions.map(s => s.status)).toEqual(['cached', 'cached']);
      expect(failing.state.sessions.find(s => s.id === 'session-A')!.scanCapture).toBe(captureA);
      expect(failing.state.sessions.find(s => s.id === 'session-B')!.scanCapture).toBe(captureB);
      expect(failing.quotaReads).toEqual([]);
      expect([tabA.scanCapture, tabB.scanCapture]).toEqual([captureA, captureB]);
    });
  });

  it.each(['switch', 'disconnect'] as const)('discards a scan that finishes after a %s', async kind => {
    const scan = deferred<ScanResult>();
    const f = fixture('usable quota', { holdFirstProfileRead: false, scan: () => scan.promise });
    const running = f.runtime.scan();
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
    f.invalidate(kind);
    scan.resolve(completeScan);
    await running;
    expect(scanWrites(f.persist)).toEqual([]);
    expect(cancelledLabel(f.activityLog)).toHaveLength(1);
  });

  // #960 review low 1: the automatic scan started inside fetchStorageQuota
  // captured the quota from its render closure, older than the figure the
  // fetch had just shown, and put that stale value back on cancel or failure.
  it.each(['cancelled', 'failed'] as const)('keeps the quota a refresh just set when its automatic scan is %s', async outcome => {
    const f = fixture('usable quota', {
      holdFirstProfileRead: false,
      scan: async () => {
        if (outcome === 'failed') throw new Error('listing refused');
        return { ...completeScan, used: 0, file_count: 0, truncated: true, cancelled: true, method: 'cancelled' };
      },
    });
    await f.runtime.fetchQuota('webdav');
    await vi.waitFor(() => expect(f.activityLog.updateEntry).toHaveBeenCalled());
    expect(f.quota.current).toEqual({ used: 5, total: 100, free: 95 });
    expect(scanWrites(f.persist)).toEqual([]);
  });

  // #960 review low 6: a connection change while the progress listener was
  // being registered returned early and left the entry "running" for good.
  it('closes its activity entry when the connection changes before the scan request', async () => {
    const listening = deferred<() => void>();
    const f = fixture('usable quota', { holdFirstProfileRead: false, listen: () => listening.promise });
    const running = f.runtime.scan();
    await vi.waitFor(() => expect(f.activityLog.log).toHaveBeenCalled());
    f.invalidate('switch');
    listening.resolve(vi.fn());
    await running;
    expect(f.commands.map(c => c.command)).not.toContain('provider_scan_used');
    expect(f.activityLog.updateEntry).toHaveBeenCalledWith('log',
      expect.objectContaining({ status: 'success', message: 'transfer.cancelled' }));
  });
});

// A preset that reports usage on request (Tigris) can still be refused it: the
// connection then behaves as plain S3 instead of ending on an empty bar.
describe('App usage on request that is not available', () => {
  // The figure read from the API is not a running total: an upload that
  // replaces an object adds nothing, and one read per upload is billed.
  it('does not add the bytes of an upload to the usage a Tigris profile read', async () => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, reportsUsage: true, protocol: 's3' });
    f.quota.current = { used: 50, total: 0, free: 0 };
    f.runtime.afterTransfer({ direction: 'upload', bytes: 10 });
    await settle();
    expect(f.quota.current).toEqual({ used: 50, total: 0, free: 0 });
    expect(f.mergeProfile).not.toHaveBeenCalled();
    expect(f.commands.map(c => c.command)).not.toContain('provider_storage_info');
  });

  it('still adds the bytes of an upload on plain S3', async () => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, protocol: 's3' });
    f.quota.current = { used: 50, total: 0, free: 0 };
    f.runtime.afterTransfer({ direction: 'upload', bytes: 10 });
    await settle();
    expect(f.quota.current).toMatchObject({ used: 60 });
  });

  it('starts the opted-in first scan when the usage call is refused', async () => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, reportsUsage: true, storageInfoFails: true });
    await f.runtime.fetchQuota('s3');
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
    expect(f.commands.map(c => c.command)[0]).toBe('provider_storage_info');
  });

  it('shows the cached figure of an earlier scan when the usage call is refused', async () => {
    const f = fixture('no quota API', {
      holdFirstProfileRead: false, reportsUsage: true, storageInfoFails: true,
      lastQuota: { used: 7, total: 0, usedSource: 'scan' },
    });
    await f.runtime.fetchQuota('s3');
    expect(f.quota.current).toMatchObject({ used: 7 });
    expect(f.commands.map(c => c.command)).not.toContain('provider_scan_used');
  });

  it('starts the opted-in scan when the cached figure came from the API and the call is now refused', async () => {
    const f = fixture('no quota API', {
      holdFirstProfileRead: false, reportsUsage: true, storageInfoFails: true,
      lastQuota: { used: 7, total: 0, usedSource: 'api' },
    });
    await f.runtime.fetchQuota('s3');
    expect(f.quota.current).toMatchObject({ used: 7 });
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
  });

  it('still clears the bar when a provider that is not such a preset fails', async () => {
    const f = fixture('usable quota', { holdFirstProfileRead: false,
      storageInfoError: 'Failed to get storage info: Server error: Quota request failed: HTTP 503 Service Unavailable' });
    f.quota.current = { used: 5, total: 100, free: 95 };
    await f.runtime.fetchQuota('webdav');
    expect(f.quota.current).toBeNull();
    expect(f.commands.map(c => c.command)).not.toContain('provider_scan_used');
  });
});

// #958: a scan keeps the denominator on screen, reports its running figure as
// it goes, and does not reset the quota to zero when it starts.
describe('App used-storage scan display', () => {
  type Progress = (event: { payload: { used: number; file_count: number; scanning: boolean } }) => void;
  const withProgress = () => {
    let emit!: Progress;
    const listen = async (_event: string, handler: Progress) => { emit = handler; return vi.fn(); };
    return { listen: listen as unknown as () => Promise<() => void>, emit: (...a: Parameters<Progress>) => emit(...a) };
  };

  it('keeps the total on screen while the scan grows and after it ends', async () => {
    const scan = deferred<ScanResult>();
    const progress = withProgress();
    const f = fixture('usable quota', { holdFirstProfileRead: false, scan: () => scan.promise, listen: progress.listen });
    f.quota.current = { used: 5, total: 100, free: 95 };
    const running = f.runtime.scan();
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
    // Started, nothing reported yet: the figure on screen is not reset.
    expect(f.quota.current).toEqual({ used: 5, total: 100, free: 95 });
    progress.emit({ payload: { used: 40, file_count: 3, scanning: true } });
    expect(f.quota.current).toEqual({ used: 40, total: 100, free: 60, files: 3 });
    progress.emit({ payload: { used: 80, file_count: 7, scanning: true } });
    expect(f.quota.current).toEqual({ used: 80, total: 100, free: 20, files: 7 });
    scan.resolve({ ...completeScan, used: 90, file_count: 9 });
    await running;
    expect(f.quota.current).toEqual({ used: 90, total: 100, free: 10, files: 9 });
  });

  it('ends on the total on screen even when React runs the updates late', async () => {
    const f = fixture('usable quota', { holdFirstProfileRead: false, deferUpdates: true });
    f.quota.current = { used: 5, total: 100, free: 95 };
    await f.runtime.scan();
    // Nothing was applied while the scan ran; React renders afterwards.
    expect(f.quota.current).toEqual({ used: 5, total: 100, free: 95 });
    f.flush();
    expect(f.quota.current).toEqual({ used: 123, total: 100, free: 0, files: 1 });
  });

  it('ends on the total on screen when the scan reports no progress', async () => {
    const f = fixture('usable quota', { holdFirstProfileRead: false });
    f.quota.current = { used: 5, total: 100, free: 95 };
    await f.runtime.scan();
    expect(f.quota.current).toEqual({ used: 123, total: 100, free: 0, files: 1 });
  });

  it('puts back the figure a suspect empty scan replaced', async () => {
    const scan = deferred<ScanResult>();
    const progress = withProgress();
    const f = fixture('usable quota', { holdFirstProfileRead: false, scan: () => scan.promise, listen: progress.listen });
    f.quota.current = { used: 5, total: 100, free: 95 };
    const running = f.runtime.scan();
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
    progress.emit({ payload: { used: 0, file_count: 0, scanning: false } });
    expect(f.quota.current).toEqual({ used: 0, total: 100, free: 100, files: 0 });
    // Folders listed, no file counted: a Depth: infinity read as Depth: 1.
    scan.resolve({ ...completeScan, used: 0, file_count: 0, dir_count: 4 });
    await running;
    expect(f.quota.current).toEqual({ used: 5, total: 100, free: 95 });
  });

  it('shows the running figure with no total too', async () => {
    const scan = deferred<ScanResult>();
    const progress = withProgress();
    const f = fixture('no quota API', { holdFirstProfileRead: false, scan: () => scan.promise, listen: progress.listen });
    const running = f.runtime.scan();
    await vi.waitFor(() => expect(f.commands.map(c => c.command)).toContain('provider_scan_used'));
    progress.emit({ payload: { used: 40, file_count: 3, scanning: true } });
    expect(f.quota.current).toEqual({ used: 40, total: 0, free: 0, files: 3 });
    scan.resolve(completeScan);
    await running;
  });
});

describe('App used-storage scan root', () => {
  // A Proton Drive profile on the CLI opens in My Files (Requested 79), so its
  // saved folder is under My Files: the scan it runs by itself on connect still
  // counts every section from `/`, while a scan asked from the status bar starts
  // where the profile does, as for every other provider.
  it.each([
    ['proton', true, '/'],
    ['proton', false, '/my-files/docs'],
    ['webdav', true, '/my-files/docs'],
  ] as const)('a %s profile with a saved folder, automatic %s, scans from %s', async (protocol, automatic, root) => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, protocol, initialPath: '/my-files/docs' });
    await (f.runtime.scan as (options: { automatic: boolean }) => Promise<void>)({ automatic });
    const roots = f.invoke.mock.calls
      .filter(([command]) => command === 'provider_scan_used')
      .map(([, args]) => (args as { path: string }).path);
    expect(roots).toEqual([root]);
  });

  // A hosted Nextcloud WebDAV root saved as the start folder opens the root:
  // the scan starts there too, never at the legacy path, which the provider
  // would join under the root a second time. A crypt-bound profile opens
  // where a plain one does, as its connection does.
  it.each([
    ['/remote.php/dav/files/alice/', false, '/'],
    ['/remote.php/dav/files/alice/Docs/', false, '/remote.php/dav/files/alice/Docs/'],
    ['/remote.php/dav/files/alice/', true, '/'],
    ['/remote.php/dav/files/alice/Docs/', true, '/remote.php/dav/files/alice/Docs/'],
  ] as const)('a Murena profile saved at %s (crypt %s) scans from %s', async (initialPath, cryptBound, root) => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, initialPath,
      providerId: 'murena', username: 'alice', cryptBound });
    await (f.runtime.scan as (options: { automatic: boolean }) => Promise<void>)({ automatic: false });
    const roots = f.invoke.mock.calls
      .filter(([command]) => command === 'provider_scan_used')
      .map(([, args]) => (args as { path: string }).path);
    expect(roots).toEqual([root]);
  });

  // The old Jianguoyun preset saved `/dav/` under a server URL already ending
  // in `/dav`: a plain profile opens the root, so the scan starts there; a
  // profile with an encrypted folder bound keeps `/dav/`, as its connection
  // does. Under a server URL without that path, `/dav` is a folder of its own.
  it.each([
    ['https://dav.jianguoyun.com/dav', '/dav/', false, '/'],
    ['https://dav.jianguoyun.com/dav/', '/dav', false, '/'],
    ['https://dav.jianguoyun.com/dav', '/dav/', true, '/dav/'],
    ['https://dav.jianguoyun.com/dav', '/dav/projects', false, '/dav/projects'],
    ['https://dav.jianguoyun.com', '/dav/', false, '/dav/'],
  ] as const)('a Jianguoyun profile on %s saved at %s (crypt %s) scans from %s', async (host, initialPath, cryptBound, root) => {
    // The tab is the profile's own connection: it opened the saved server.
    const f = fixture('no quota API', { holdFirstProfileRead: false, initialPath,
      providerId: 'jianguoyun', host, cryptBound, livePort: 443 });
    await (f.runtime.scan as (options: { automatic: boolean }) => Promise<void>)({ automatic: false });
    const roots = f.invoke.mock.calls
      .filter(([command]) => command === 'provider_scan_used')
      .map(([, args]) => (args as { path: string }).path);
    expect(roots).toEqual([root]);
  });

  // #1712 review: a tab the profile does not own keeps no claim on its start
  // folder when it captured a folder of its own; with a capture it scans that.
  it('scans the capture of a tab on another port than the profile names, not the profile start', async () => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, initialPath: '/dav/',
      providerId: 'jianguoyun', username: 'a@b.c', host: 'dav.jianguoyun.com/dav', davFolder: 'present', port: 8443, livePort: 443 });
    f.session.scanCapture = scanCaptureOf(f.params, '/');
    await (f.runtime.scan as (options: { automatic: boolean }) => Promise<void>)({ automatic: false });
    expect(f.scanArgs).toEqual([{ path: '/' }]);
  });

  // #1712 review: the saved start cleared after the tab opened must not move
  // the scan off the folder the tab's connect opened; a tab that opened no
  // folder (the connect landed in the login folder) scans where it stands.
  it('keeps the folder a tab opened when the saved start folder is cleared, and the current folder otherwise', async () => {
    const options = { holdFirstProfileRead: false, protocol: 'webdav', providerId: 'jianguoyun', username: 'u',
      host: 'https://dav.jianguoyun.com', livePort: 443, initialPath: '', davFolder: 'present' } as const;
    const opened = fixture('usable quota', options);
    opened.session.scanCapture = scanCaptureOf(opened.params, '/photos');
    await opened.runtime.scan();
    expect(opened.scanArgs).toEqual([{ path: '/photos' }]);
    // Control: a capture of a connect that opened no folder (it carries `start`).
    const landed = fixture('usable quota', options);
    landed.session.scanCapture = scanCaptureOf(landed.params, '/', '/home/u');
    await landed.runtime.scan();
    expect(landed.scanArgs).toEqual([{ path: '/A' }]);
    // Control: no capture at all.
    const bare = fixture('usable quota', options);
    await bare.runtime.scan();
    expect(bare.scanArgs).toEqual([{ path: '/A' }]);
  });

  // A saved "present" is about the endpoint the profile names: a tab with no
  // capture of its own on the same bare host and another port is not the
  // profile's connection, so it scans the folder it stands in (#1712 review);
  // the saved port scans the real `dav` folder.
  it.each([
    [8443, '/dav/'],
    [443, '/A'],
    [8444, '/A'],
  ] as const)('a Jianguoyun profile with a stored dav folder on port 8443, live on %s, scans from %s', async (livePort, root) => {
    const f = fixture('no quota API', { holdFirstProfileRead: false, initialPath: '/dav/',
      providerId: 'jianguoyun', username: 'a@b.c', host: 'dav.jianguoyun.com/dav', davFolder: 'present', port: 8443, livePort });
    await (f.runtime.scan as (options: { automatic: boolean }) => Promise<void>)({ automatic: false });
    const roots = f.invoke.mock.calls
      .filter(([command]) => command === 'provider_scan_used')
      .map(([, args]) => (args as { path: string }).path);
    expect(roots).toEqual([root]);
  });
});

describe('scanMeasuresProfileStart on long paths', () => {
  const params = { protocol: 'webdav', server: 'https://dav.example.test/dav', port: 443, username: 'u', savedServerId: 'P', options: {} };
  const profileOf = (initialPath: string) => ({ id: 'P', protocol: 'webdav', host: 'https://dav.example.test/dav', port: 443, username: 'u', initialPath, options: {} });
  const tab = { params, savedServerId: 'P', currentPath: '/photos', capture: null } as never;

  it('compares a scan root with an interior slash run in linear time and keeps interior slashes', () => {
    const run = '/'.repeat(50000);
    const started = performance.now();
    expect(scanMeasuresProfileStart(profileOf('/photos') as never, tab, `/a${run}b`, false)).toBe(false);
    expect(performance.now() - started).toBeLessThan(500);
    // Controls: trailing slashes are ignored, interior ones are kept, and a
    // slash-only root is the root `/` of a profile that names no start.
    expect(scanMeasuresProfileStart(profileOf('/photos') as never, tab, '/photos///', false)).toBe(true);
    expect(scanMeasuresProfileStart(profileOf('/photos') as never, tab, '/photos//x', false)).toBe(false);
    expect(scanMeasuresProfileStart(profileOf('') as never, tab, '///', false)).toBe(true);
  });
});

/** What the server says about its quota decides what is saved and what the
 *  status bar may still show of an earlier figure. */
describe('App quota: the answer of the server', () => {
  const NONE = 'Failed to get storage info: Operation not supported: storage_info';
  const api = { used: 0, total: 42_949_672_960, usedSource: 'api' };
  const scan = { used: 700, total: 42_949_672_960, usedSource: 'scan' };
  const read = async (mode: Mode, options: Parameters<typeof fixture>[1]) => {
    const f = fixture(mode, { holdFirstProfileRead: false, autoScan: false, ...options });
    await f.runtime.fetchQuota('webdav');
    await settle();
    const [profile] = await f.profiles();
    const calls = f.persist.mock.calls as Array<[string, unknown, ((server: unknown) => boolean)?]>;
    return {
      shown: f.quota.current,
      // Written only if the profile stored at that moment still allows it.
      saved: calls.filter(([, , allows]) => !allows || allows(profile)).map(([id, answer]) => [id, answer]),
      scanned: f.commands.some(c => c.command === 'provider_scan_used'),
    };
  };
  // Refused with "not supported", or answered with neither used nor total.
  const ways: Array<[string, Mode, string | undefined]> = [
    ['a refusal', 'usable quota', NONE],
    ['an answer without figures', 'empty quota', undefined],
  ];
  it.each(ways)('%s is saved, and an earlier API figure is not shown again', async (_way, mode, storageInfoError) => {
    expect(await read(mode, { storageInfoError, lastQuota: api }))
      .toEqual({ shown: null, saved: [['A', 'unsupported']], scanned: false });
  });
  it.each(ways)('after %s a scan and a manual total are still shown', async (_way, mode, storageInfoError) => {
    const scanned = await read(mode, { storageInfoError, lastQuota: scan });
    expect(scanned.shown).toMatchObject({ used: 700, total: 0 });
    const capped = await read(mode, { storageInfoError, lastQuota: scan, manualTotalBytes: 1000 });
    expect(capped.shown).toMatchObject({ used: 700, total: 1000, free: 300 });
    const cap = await read(mode, { storageInfoError, lastQuota: api, manualTotalBytes: 1000 });
    expect(cap.shown).toMatchObject({ used: 0, total: 1000 });
  });
  const REFUSED = 'Failed to get storage info: Operation not supported: Quota request refused: HTTP 403 Forbidden';
  const DENIED = 'Failed to get storage info: Permission denied: HTTP 403';
  const failures = [
    'Failed to get storage info: Authentication failed: Invalid credentials',
    'Failed to get storage info: Server error: Quota request failed: HTTP 503 Service Unavailable',
    'Storage metadata request timed out after 30s',
  ];
  it.each([...failures, REFUSED, DENIED])('what is known stays saved and shown after: %s', async storageInfoError => {
    const reported = await read('usable quota', { storageInfoError, lastQuota: api });
    expect(reported).toMatchObject({ saved: [], shown: { used: 0, total: 42_949_672_960 } });
    const scanned = await read('usable quota', { storageInfoError, lastQuota: scan, manualTotalBytes: 1000 });
    expect(scanned).toMatchObject({ saved: [], shown: { used: 700, total: 1000 } });
    const cap = await read('usable quota', { storageInfoError, manualTotalBytes: 1000 });
    expect(cap.shown).toMatchObject({ used: 0, total: 1000 });
  });
  // Without it the card goes on asking to connect once, after every connect.
  it.each([REFUSED, DENIED])('a profile without a figure remembers a lasting refusal: %s', async storageInfoError => {
    expect((await read('usable quota', { storageInfoError })).saved).toEqual([['A', 'unsupported']]);
  });
  it.each(failures)('a profile without a figure remembers no passing failure: %s', async storageInfoError => {
    expect((await read('usable quota', { storageInfoError })).saved).toEqual([]);
  });
  it('the opted-in first scan starts after a lasting refusal, not after a passing failure', async () => {
    for (const storageInfoError of [NONE, REFUSED, DENIED]) {
      expect((await read('usable quota', { storageInfoError, autoScan: true })).scanned, storageInfoError).toBe(true);
    }
    for (const storageInfoError of failures) {
      expect((await read('usable quota', { storageInfoError, autoScan: true })).scanned, storageInfoError).toBe(false);
    }
  });
  it('keeps the saved limit after a refused WebDAV read and an opted-in scan', async () => {
    const { saved, shown } = await read('usable quota', { storageInfoError: REFUSED, lastQuota: api, autoScan: true });
    expect(saved).toEqual([['A', expect.objectContaining({ used: 123, usedSource: 'scan' })]]);
    expect(shown).toMatchObject({ used: 123, total: api.total });
    const answer = saved[0][1] as QuotaFigure;
    const profile = { id: 'A', name: 'A', username: 'a', host: 'dav.example', port: 443, protocol: 'webdav',
      lastQuota: { ...api, usedSource: 'api', totalSource: 'api', fetched_at: 'before' } } as const;
    expect(quotaView(withQuotaAnswer(profile, answer, 'now'))).toEqual({ kind: 'full', used: 123, total: api.total });
    const removed = { ...profile, lastQuota: { ...profile.lastQuota, totalSource: 'manual' as const } };
    expect(quotaView(withQuotaAnswer(removed, answer, 'now'))).toEqual({ kind: 'used', used: 123 });
    const noLimit = withQuotaAnswer(profile, 'unsupported', 'then');
    expect(quotaView(withQuotaAnswer(noLimit, answer, 'now'))).toEqual({ kind: 'used', used: 123 });
  });
  it('a failed InfiniCloud read shows what is known and saves nothing', async () => {
    const answer = await read('InfiniCloud', { infinicloudFails: true, lastQuota: api, autoScan: true });
    expect(answer).toMatchObject({ saved: [], scanned: false, shown: { used: 0, total: 42_949_672_960 } });
  });
  it('a figure is saved as one', async () => {
    expect((await read('usable quota', {})).saved)
      .toEqual([['A', expect.objectContaining({ used: 5, total: 100, usedSource: 'api' })]]);
  });
});
