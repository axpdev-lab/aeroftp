// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import APP from '../App.tsx?raw';
import TITLEBAR from '../components/CustomTitlebar.tsx?raw';
import { useTransferQueue } from '../components/TransferQueue';
import { hasActiveTransfers } from './quitApp';

/**
 * Wiring and behavioral guards for the File > Quit fix: the custom titlebar's
 * Quit must leave through the guarded quit handler (which ends in the
 * `quit_app` backend command, never `getCurrentWindow().close()`, which
 * CloseRequested turns into hide-to-tray when close-to-tray or AeroCloud is
 * on). The titlebar X button must keep `close()` so close-to-tray still works
 * there, and the Ctrl+Q useEffect must register and remove the same keydown
 * handler.
 */

/** Extract the single useEffect that handles the quit shortcut. */
function quitKeyEffect(src: string): string {
  const at = src.indexOf('isQuitShortcut(e)');
  expect(at, 'App.tsx handles the quit shortcut').toBeGreaterThan(-1);
  const start = src.lastIndexOf('useEffect(', at);
  const end = src.indexOf('}, [', at);
  expect(start).toBeGreaterThan(-1);
  expect(end).toBeGreaterThan(at);
  return src.slice(start, src.indexOf(');', end) + 1);
}

/** True when that effect adds and removes the same keydown handler. */
function registersSameHandler(effectSrc: string): boolean {
  const add = effectSrc.match(/window\.addEventListener\('keydown', (\w+), true\)/);
  const rem = effectSrc.match(/window\.removeEventListener\('keydown', (\w+), true\)/);
  return !!add && !!rem && add[1] === rem[1];
}

/** Extract `handleQuit` from App.tsx and compile it for behavioral testing. */
async function compileHandleQuit(deps: {
  activeTransferRef: { current: unknown };
  batchOperationPendingRef: { current: unknown };
  transfersInFlightRef: { current: number };
  transferQueue: { hasActiveTransfersNow: () => boolean };
  cloudSyncing: boolean;
  syncRunnerPendingRef?: { current: unknown };
  previewDirtyRef?: { current: boolean };
  localTransferActiveRef?: { current: boolean };
  setShowActivityLog: (v: boolean) => void;
  quitApp: () => Promise<void>;
  t?: (key: string) => string;
}): Promise<() => void> {
  const start = APP.indexOf('  const handleQuit = useLatestCallback(');
  expect(start).toBeGreaterThan(-1);
  const end = APP.indexOf('\n  useEffect(() => {\n    const onKeyDown =', start);
  expect(end).toBeGreaterThan(start);
  const { code } = await transformWithOxc(APP.slice(start, end), 'handle-quit.ts');
  const context = {
    useLatestCallback: (fn: unknown) => fn,
    hasActiveTransfers,
    syncRunnerPendingRef: { current: null },
    previewDirtyRef: { current: false },
    localTransferActiveRef: { current: false },
    t: deps.t ?? ((key: string) => key),
    ...deps,
  };
  return new Function(...Object.keys(context), `${code}; return handleQuit;`)(
    ...Object.values(context),
  ) as () => void;
}

/** Extract the `aeroftp-toast` listener effect from App.tsx and register it. */
async function mountToastListener(deps: {
  showToastNotifications: boolean;
  addToast: ReturnType<typeof vi.fn>;
  addToastWithAction: ReturnType<typeof vi.fn>;
}): Promise<() => void> {
  const marker = "window.addEventListener('aeroftp-toast', handler as EventListener);";
  const at = APP.indexOf(marker);
  expect(at).toBeGreaterThan(-1);
  const start = APP.lastIndexOf('  useEffect(() => {', at);
  const end = APP.indexOf('}, [addToast, addToastWithAction, showToastNotifications]);', at);
  expect(start).toBeGreaterThan(-1);
  expect(end).toBeGreaterThan(at);
  const snippet = APP.slice(start, end + '}, [addToast, addToastWithAction, showToastNotifications]);'.length);
  const { code } = await transformWithOxc(snippet, 'toast-listener.ts');
  let cleanup: (() => void) | undefined;
  const context = {
    useEffect: (fn: () => void | (() => void)) => {
      cleanup = fn() ?? undefined;
    },
    ...deps,
  };
  new Function(...Object.keys(context), code)(...Object.values(context));
  return () => cleanup?.();
}

/** Extract `withTransferGeneration` and `saveDevToolsFile` from App.tsx. */
async function compileSaveDevToolsFile(deps: {
  batchGenerationRef: { current: number };
  transfersInFlightRef: { current: number };
  invoke: ReturnType<typeof vi.fn>;
}): Promise<(content: string, file: { name: string; path: string; isRemote: boolean; target?: unknown }) => Promise<void>> {
  const genStart = APP.indexOf('  const withTransferGeneration =');
  const genEnd = APP.indexOf('\n  // Staged Start (the effect below)', genStart);
  expect(genStart).toBeGreaterThan(-1);
  expect(genEnd).toBeGreaterThan(genStart);

  const saveStart = APP.indexOf('  const saveDevToolsFile = useLatestCallback(');
  const saveEnd = APP.indexOf('\n  // `requireOverlay` is the caller', saveStart);
  expect(saveStart).toBeGreaterThan(-1);
  expect(saveEnd).toBeGreaterThan(saveStart);

  const combined = `${APP.slice(genStart, genEnd)}\n${APP.slice(saveStart, saveEnd)}`;
  const { code } = await transformWithOxc(combined, 'save-devtools-file.ts');
  class QueuedTargetChangedError extends Error {}
  const context = {
    useLatestCallback: (fn: unknown) => fn,
    t: (key: string) => key,
    notify: { error: vi.fn(), success: vi.fn() },
    QueuedTargetChangedError,
    editorTargetProblem: () => null,
    humanLog: {
      logStart: () => 'log-1',
      logSuccess: vi.fn(),
      logError: vi.fn(),
      logRaw: vi.fn(),
    },
    formatBytes: (n: number) => `${n} B`,
    captureGuiTarget: async () => 'gui-target-1',
    isTargetChangedRefusal: () => false,
    loadRemoteFiles: vi.fn(async () => undefined),
    refreshLocalPanelForPath: vi.fn(async () => undefined),
    parentDir: (p: string) => p,
    ...deps,
  };
  return new Function(...Object.keys(context), `${code}; return saveDevToolsFile;`)(
    ...Object.values(context),
  );
}

describe('quit wiring guards', () => {
  it('onQuit in App.tsx is the guarded handleQuit, never a window close', () => {
    const line = APP.split('\n').find((l) => l.includes('onQuit={'));
    expect(line, 'App.tsx passes an onQuit prop').toBeDefined();
    expect(line).toContain('handleQuit');
    expect(line).not.toContain('close()');
  });

  it('handleQuit refuses to quit during an active transfer and otherwise calls quitApp', () => {
    const at = APP.indexOf('const handleQuit =');
    expect(at).toBeGreaterThan(-1);
    const end = APP.indexOf('});', APP.indexOf('quitApp()', at));
    const body = APP.slice(at, end);
    expect(body).toContain('hasActiveTransfers({');
    expect(body).toContain('cloudSyncing');
    expect(body).toContain('important: true');
    expect(body).toContain('transfer.crossProfile.transferInProgress');
    expect(body).toContain('quitApp()');
  });

  it('the quit useEffect registers and removes the same keydown handler and calls handleQuit', () => {
    const effect = quitKeyEffect(APP);
    expect(registersSameHandler(effect)).toBe(true);
    expect(effect).toContain('handleQuit()');
  });

  it('negative case: removing the registration makes the guard fail', () => {
    const effect = quitKeyEffect(APP);
    const sabotaged = effect.replace(/window\.addEventListener\('keydown', \w+, true\);/, '');
    expect(registersSameHandler(sabotaged)).toBe(false);
  });

  it('the titlebar File > Quit menu entry still calls onQuit', () => {
    expect(TITLEBAR).toContain("{ label: t('menu.quit'), shortcut: 'Ctrl+Q', onClick: onQuit }");
  });

  it('the titlebar X button (handleClose) still uses getCurrentWindow().close()', () => {
    const start = TITLEBAR.indexOf('const handleClose =');
    expect(start).toBeGreaterThan(-1);
    const body = TITLEBAR.slice(start, start + 200);
    expect(body).toContain('getCurrentWindow().close()');
  });
});

describe('quit guard behavioral regressions', () => {
  let root: Root | null = null;
  let host: HTMLDivElement | null = null;

  beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
  });

  afterEach(async () => {
    await act(async () => root?.unmount());
    host?.remove();
    root = null;
    host = null;
  });

  it('7ALiVn & 7ALiVQ: active transfers or AeroCloud sync prevent quitApp(), idle calls it once', async () => {
    const quitApp = vi.fn(async () => undefined);
    const setShowActivityLog = vi.fn();

    // Idle: quitApp() runs once.
    const idleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      setShowActivityLog,
      quitApp,
    });
    idleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);
    expect(setShowActivityLog).not.toHaveBeenCalled();

    // Active transfer: quitApp() is NOT called.
    quitApp.mockClear();
    const busyQuit = await compileHandleQuit({
      activeTransferRef: { current: { id: 't1' } },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      setShowActivityLog,
      quitApp,
    });
    busyQuit();
    expect(quitApp).not.toHaveBeenCalled();
    expect(setShowActivityLog).toHaveBeenCalledWith(true);

    // AeroCloud syncing: quitApp() is NOT called.
    quitApp.mockClear();
    setShowActivityLog.mockClear();
    const cloudQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: true,
      setShowActivityLog,
      quitApp,
    });
    cloudQuit();
    expect(quitApp).not.toHaveBeenCalled();
    expect(setShowActivityLog).toHaveBeenCalledWith(true);

    // Backend refusal (cloud_sync_in_progress, e.g. worker still running past stop timeout):
    // surfaces Activity Log + important warning toast.
    setShowActivityLog.mockClear();
    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      const backendBlockedQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        setShowActivityLog,
        quitApp: vi.fn(async () => {
          throw new Error('cloud_sync_in_progress');
        }),
      });
      backendBlockedQuit();
      await Promise.resolve();
      await Promise.resolve();
      expect(setShowActivityLog).toHaveBeenCalledWith(true);
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'transfer.crossProfile.transferInProgress',
        undefined,
        undefined,
      );
    } finally {
      unmountToast();
    }
  });

  it('7ALiVU: pending save_remote_file refuses quit and settling it allows quit (resolve and reject)', async () => {
    for (const outcome of ['resolve', 'reject'] as const) {
      const batchGenerationRef = { current: 0 };
      const transfersInFlightRef = { current: 0 };
      let settleSave!: () => void;
      let failSave!: (err: Error) => void;
      const invoke = vi.fn((cmd: string) => {
        if (cmd === 'provider_connection_generation') return Promise.resolve(1);
        if (cmd === 'save_remote_file') {
          return new Promise<void>((resolve, reject) => {
            settleSave = resolve;
            failSave = reject;
          });
        }
        return Promise.resolve(undefined);
      });
      const saveDevToolsFile = await compileSaveDevToolsFile({
        batchGenerationRef,
        transfersInFlightRef,
        invoke,
      });
      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef,
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        setShowActivityLog: vi.fn(),
        quitApp,
      });

      const pending = saveDevToolsFile('hello', {
        name: 'note.txt',
        path: '/note.txt',
        isRemote: true,
        target: { sessionId: 's1' },
      });
      // Let microtasks advance to save_remote_file.
      await Promise.resolve();
      await Promise.resolve();
      expect(transfersInFlightRef.current).toBe(1);

      // Quit while save_remote_file is pending must be refused.
      handleQuit();
      expect(quitApp).not.toHaveBeenCalled();

      if (outcome === 'resolve') {
        settleSave();
        await pending;
      } else {
        failSave(new Error('network reset'));
        await expect(pending).rejects.toThrow('network reset');
      }
      expect(transfersInFlightRef.current).toBe(0);

      // Once settled, Quit proceeds.
      handleQuit();
      expect(quitApp).toHaveBeenCalledTimes(1);
    }
  });

  it('7ALiVc: refused quit still shows its warning toast when showToastNotifications is false', async () => {
    const addToast = vi.fn();
    const addToastWithAction = vi.fn();
    const unmount = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction,
    });
    try {
      // Ambient toast without important:true is suppressed when notifications are off.
      window.dispatchEvent(
        new CustomEvent('aeroftp-toast', { detail: { type: 'info', title: 'ambient' } }),
      );
      expect(addToast).not.toHaveBeenCalled();

      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 1 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        setShowActivityLog: vi.fn(),
        quitApp,
      });
      handleQuit();
      expect(quitApp).not.toHaveBeenCalled();
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'transfer.crossProfile.transferInProgress',
        undefined,
        undefined,
      );
    } finally {
      unmount();
    }
  });

  it('7ALiVh: idle journal-restored row allows quit, retried queued row refuses quit', async () => {
    let queue!: ReturnType<typeof useTransferQueue>;
    const Probe = () => {
      queue = useTransferQueue();
      return null;
    };
    await act(async () => {
      root!.render(createElement(Probe));
    });

    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: queue,
      cloudSyncing: false,
      setShowActivityLog: vi.fn(),
      quitApp,
    });

    // Case 1: journal entry restored, not retried -> Quit proceeds.
    let restoredId = '';
    await act(async () => {
      restoredId = queue.addItem('backup.tar', '/backup.tar', 2048, 'upload', { restored: true });
    });
    expect(queue.getItemNow(restoredId)?.status).toBe('pending');
    expect(queue.getItemNow(restoredId)?.restored).toBe(true);
    handleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);

    // Case 2: per-item retry on the restored entry, still queued as pending -> Quit refused.
    quitApp.mockClear();
    await act(async () => {
      queue.retryItem(restoredId);
    });
    expect(queue.getItemNow(restoredId)?.status).toBe('pending');
    expect(queue.getItemNow(restoredId)?.restored).toBe(false);
    handleQuit();
    expect(quitApp).not.toHaveBeenCalled();
  });

  it('7AOOvB: bulk retryAllFailed clears restored flag and makes hasActiveTransfersNow true synchronously', async () => {
    let queue!: ReturnType<typeof useTransferQueue>;
    const Probe = () => {
      queue = useTransferQueue();
      return null;
    };
    await act(async () => {
      root!.render(createElement(Probe));
    });

    let failedRestoredId = '';
    await act(async () => {
      failedRestoredId = queue.addItem('bulk.bin', '/bulk.bin', 512, 'upload', { restored: true });
      queue.failTransfer(failedRestoredId, 'Connection reset');
    });
    expect(queue.getItemNow(failedRestoredId)?.status).toBe('error');
    expect(queue.getItemNow(failedRestoredId)?.restored).toBe(true);
    expect(queue.hasActiveTransfersNow()).toBe(false);

    let retriedIds: string[] = [];
    await act(async () => {
      retriedIds = queue.retryAllFailed();
      expect(queue.getItemNow(failedRestoredId)?.restored).toBe(false);
      expect(queue.hasActiveTransfersNow()).toBe(true);
    });
    expect(retriedIds).toEqual([failedRestoredId]);
  });

  it('7AOOu-: pending delete-only AeroSync runner refuses quit and settling it allows quit', async () => {
    const syncRunnerPendingRef = { current: Promise.resolve() as Promise<void> | null };
    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      syncRunnerPendingRef,
      setShowActivityLog: vi.fn(),
      quitApp,
    });

    handleQuit();
    expect(quitApp).not.toHaveBeenCalled();

    syncRunnerPendingRef.current = null;
    handleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);
  });

  it('7AOOvA: pending local-to-local copy refuses quit and settling it allows quit', async () => {
    const genStart = APP.indexOf('  const withTransferGeneration =');
    const genEnd = APP.indexOf('\n  // Staged Start (the effect below)', genStart);
    const localStart = APP.indexOf('  const transferLocalSelectionAcrossPanels = useCallback(');
    const localEnd = APP.indexOf('\n  // Keep the F5/F6 forward ref', localStart);
    expect(localStart).toBeGreaterThan(-1);
    expect(localEnd).toBeGreaterThan(localStart);
    const { code } = await transformWithOxc(
      `${APP.slice(genStart, genEnd)}\n${APP.slice(localStart, localEnd)}`,
      'local-transfer.ts',
    );
    const batchGenerationRef = { current: 0 };
    const transfersInFlightRef = { current: 0 };
    let resolveCopy!: () => void;
    const invoke = vi.fn((cmd: string) => {
      if (cmd === 'copy_local_file') {
        return new Promise<void>((resolve) => {
          resolveCopy = resolve;
        });
      }
      return Promise.resolve([]);
    });
    const ctx = {
      useCallback: (fn: unknown) => fn,
      useLatestCallback: (fn: unknown) => fn,
      batchGenerationRef,
      transfersInFlightRef,
      activeLocalPanelId: 'local',
      selectedLocalFiles: new Set(['big.iso']),
      selectedLocalFiles2: new Set<string>(),
      localFiles: [{ name: 'big.iso', path: '/src/big.iso', is_dir: false, size: 100 }],
      localFiles2: [],
      sortedLocalFiles: [{ name: 'big.iso', path: '/src/big.iso', is_dir: false, size: 100 }],
      sortedLocalFiles2: [],
      currentLocalPath: '/src',
      currentLocalPath2: '/dst',
      selectedLocalTrees: (rows: unknown[]) => rows,
      localRowNameClashes: () => [],
      asLocalFileEntry: (r: unknown) => r,
      invoke,
      setConfirmDialog: vi.fn(),
      loadLocalFiles: vi.fn(async () => undefined),
      loadLocalFiles2: vi.fn(async () => undefined),
      notify: { error: vi.fn(), success: vi.fn(), info: vi.fn() },
      t: (k: string) => k,
    };
    const transferLocal = new Function(
      ...Object.keys(ctx),
      `${code}; return transferLocalSelectionAcrossPanels;`,
    )(...Object.values(ctx)) as (mode: 'copy' | 'move') => Promise<void>;

    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef,
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      setShowActivityLog: vi.fn(),
      quitApp,
    });

    const pendingCopy = transferLocal('copy');
    await Promise.resolve();
    expect(transfersInFlightRef.current).toBe(1);
    handleQuit();
    expect(quitApp).not.toHaveBeenCalled();

    resolveCopy();
    await pendingCopy;
    expect(transfersInFlightRef.current).toBe(0);
    handleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);
  });

  it('CodeRabbit on #1685: unsaved preview edits refuse quit; clearing them allows it', async () => {
    const previewDirtyRef = { current: true };
    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      previewDirtyRef,
      setShowActivityLog: vi.fn(),
      quitApp,
    });

    handleQuit();
    expect(quitApp).not.toHaveBeenCalled();

    previewDirtyRef.current = false;
    handleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);
  });

  it('CodeRabbit on #1685: an edit landing while the backend waits on the worker is rechecked on refusal', async () => {
    const previewDirtyRef = { current: false };
    const setShowActivityLog = vi.fn();
    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      let rejectQuit!: (e: Error) => void;
      const quitApp = vi.fn(
        () => new Promise<void>((_res, rej) => { rejectQuit = rej; }),
      );
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        previewDirtyRef,
        setShowActivityLog,
        quitApp,
      });

      handleQuit();
      expect(quitApp).toHaveBeenCalledTimes(1);
      // The user edits the image while the backend waits on the worker.
      previewDirtyRef.current = true;
      rejectQuit(new Error('cloud_sync_in_progress'));
      await Promise.resolve();
      await Promise.resolve();
      // The refusal toast must be the dirty-preview one, not the generic
      // in-progress one.
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );
    } finally {
      unmountToast();
    }
  });

  it('CodeRabbit on #1685: a pending internal local drag copy refuses quit', async () => {
    const localTransferActiveRef = { current: true };
    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      localTransferActiveRef,
      setShowActivityLog: vi.fn(),
      quitApp,
    });

    handleQuit();
    expect(quitApp).not.toHaveBeenCalled();

    localTransferActiveRef.current = false;
    handleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);
  });
});
