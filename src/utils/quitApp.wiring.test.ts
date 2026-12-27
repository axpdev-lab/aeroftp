// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { FormDraft } from '../components/IntroHub/formDraft';
import desktop from '../../src-tauri/capabilities/default.json';
import { act, createElement } from 'react';
import { unlockCount, unlocksSettled } from './unlockCount';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(async (_cmd: string, _args?: Record<string, unknown>) => undefined as unknown),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: tauriMocks.invoke }));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => undefined),
}));
vi.mock('@monaco-editor/react', async () => {
  const React = await import('react');
  return {
    default: ({
      defaultValue,
      value,
      onChange,
      onMount,
    }: {
      defaultValue?: string;
      value?: string;
      onChange?: (val: string) => void;
      onMount?: (editor: unknown, monaco: unknown) => void;
    }) => {
      const valRef = React.useRef(value ?? defaultValue ?? '');
      const onChangeRef = React.useRef(onChange);
      onChangeRef.current = onChange;
      const textareaRef = React.useRef<HTMLTextAreaElement | null>(null);
      const setVal = React.useCallback((v: string) => {
        valRef.current = v;
        if (textareaRef.current) {
          textareaRef.current.value = v;
        }
        onChangeRef.current?.(v);
      }, []);
      React.useEffect(() => {
        if (value !== undefined && value !== valRef.current) {
          setVal(value);
        }
      }, [value, setVal]);
      React.useEffect(() => {
        if (!onMount) return;
        const editor = {
          getValue: () => valRef.current,
          setValue: setVal,
          addAction: () => ({ dispose: () => undefined }),
          layout: () => undefined,
          focus: () => undefined,
          getSelection: () => null,
          getModel: () => null,
          getPosition: () => null,
          setPosition: () => undefined,
          revealPositionInCenter: () => undefined,
          pushUndoStop: () => undefined,
          executeEdits: () => undefined,
          updateOptions: () => undefined,
        };
        const monaco = {
          editor: { defineTheme: () => undefined, setTheme: () => undefined },
          KeyMod: { CtrlCmd: 1, Shift: 2 },
          KeyCode: { KeyA: 1, KeyS: 2 },
          Range: class {},
        };
        onMount(editor, monaco);
      }, []);
      return React.createElement('textarea', {
        ref: textareaRef,
        'data-testid': 'mock-monaco-editor',
        defaultValue: value ?? defaultValue ?? '',
        onChange: (e: React.ChangeEvent<HTMLTextAreaElement>) => {
          valRef.current = e.target.value;
          onChangeRef.current?.(e.target.value);
        },
      });
    },
  };
});
vi.mock('../i18n', () => ({
  useTranslation: () => (key: string) => key,
  translate: (key: string) => key,
  useI18n: () => ({ t: (key: string) => key, language: 'en' }),
}));
vi.mock('../hooks/useDraggableModal', () => ({
  useDraggableModal: () => ({ panelProps: {}, dragHandleProps: {} }),
}));

import APP from '../App.tsx?raw';
import TITLEBAR from '../components/CustomTitlebar.tsx?raw';
import { useTransferQueue } from '../components/TransferQueue';
import { UniversalPreview } from '../components/Preview/UniversalPreview';
import { CodeEditor } from '../components/DevTools/CodeEditor';
import { SyncTabContent } from '../components/AeroSync/SyncTabContent';
import { useDragAndDrop } from '../hooks/useDragAndDrop';
import { runTrackedSync } from './completionRefresh';
import { hasActiveTransfers } from './quitApp';

/**
 * Wiring and behavioral guards for the File > Quit fix: the custom titlebar's
 * Quit must leave through the guarded two-phase quit handler (prepare_quit_app,
 * post-wait frontend recheck, cancel_prepared_quit on new work, or quit_app to
 * exit, never `getCurrentWindow().close()`, which CloseRequested turns into
 * hide-to-tray when close-to-tray or AeroCloud is on). The titlebar X button
 * must keep `close()` so close-to-tray still works there, and the Ctrl+Q
 * useEffect must register and remove the same keydown handler.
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
  cloudSyncing?: boolean;
  cloudSyncingRef?: { current: boolean };
  syncRunnerPendingRef?: { current: unknown };
  aeroSyncBusyRef?: { current: boolean };
  previewDirtyRef?: { current: boolean };
  devToolsDirtyRef?: { current: boolean };
  localTransferCountRef?: { current: number };
  quitPendingRef?: { current: boolean };
  setQuitPending?: (v: boolean) => void;
  setShowActivityLog: (v: boolean) => void;
  prepareQuitApp?: () => Promise<void>;
  cancelPreparedQuit?: () => Promise<void>;
  quitApp: () => Promise<void>;
  t?: (key: string) => string;
}): Promise<() => Promise<void>> {
  const start = APP.indexOf('  const handleQuit = useLatestCallback(');
  expect(start).toBeGreaterThan(-1);
  const end = APP.indexOf('\n  useEffect(() => {\n    const onKeyDown =', start);
  expect(end).toBeGreaterThan(start);
  const { code } = await transformWithOxc(APP.slice(start, end), 'handle-quit.ts');
  const context = {
    useLatestCallback: (fn: unknown) => fn,
    hasActiveTransfers,
    cloudSyncingRef: deps.cloudSyncingRef ?? { current: Boolean(deps.cloudSyncing) },
    syncRunnerPendingRef: { current: null },
    aeroSyncBusyRef: { current: false },
    previewDirtyRef: { current: false },
    devToolsDirtyRef: { current: false },
    localTransferCountRef: { current: 0 },
    formsGuardRef: { current: () => null },
    quitPendingRef: { current: false },
    setQuitPending: vi.fn(),
    setFormsLocked: vi.fn(),
    setLockedRefusal: vi.fn(),
    quitLocked: () => false,
    prepareQuitApp: deps.prepareQuitApp ?? vi.fn(async () => undefined),
    cancelPreparedQuit: deps.cancelPreparedQuit ?? vi.fn(async () => undefined),
    t: deps.t ?? ((key: string) => key),
    ...deps,
  };
  return new Function(...Object.keys(context), `${code}; return handleQuit;`)(
    ...Object.values(context),
  ) as () => Promise<void>;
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
    unlockCount, unlocksSettled,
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

/** Extract the real `local_sync_run` branch of `executeUnifiedTransferPlan` from App.tsx. */
async function compileLocalSyncExecutor(deps: {
  syncRunnerPendingRef: { current: Promise<void> | null };
  invoke: ReturnType<typeof vi.fn>;
}): Promise<(plan: {
  pairKind: 'local-local';
  mode: 'sync' | 'backup' | 'mirror' | 'bisync';
  engine: 'local-delta' | 'local-copy';
  source: { kind: 'local'; panelId: 'local' | 'local2'; path: string };
  destination: { kind: 'local'; panelId: 'local' | 'local2'; path: string };
}) => Promise<void>> {
  const start = APP.indexOf("      if (\n        plan.pairKind === 'local-local'\n        && (plan.mode === 'sync'");
  expect(start).toBeGreaterThan(-1);
  const endMarker = '          setPendingUnifiedTransferPlan(null);\n        }\n        return;\n      }';
  const end = APP.indexOf(endMarker, start);
  expect(end).toBeGreaterThan(start);
  const branch = APP.slice(start, end + endMarker.length);
  const wrapped = `async function runLocalSync(plan: any, pendingUnifiedTransferPlan: any) {\n${branch}\n}`;
  const { code } = await transformWithOxc(wrapped, 'local-sync-branch.ts');
  const context = {
    runTrackedSync,
    syncRunnerPendingRef: deps.syncRunnerPendingRef,
    invoke: deps.invoke,
    setPendingUnifiedTransferPlan: vi.fn(),
    notify: { warning: vi.fn(), success: vi.fn(), error: vi.fn() },
    t: (key: string) => key,
    loadLocalFiles: vi.fn(async () => undefined),
    loadLocalFiles2: vi.fn(async () => undefined),
  };
  const fn = new Function(...Object.keys(context), `${code}; return runLocalSync;`)(
    ...Object.values(context),
  ) as (plan: unknown, pending: unknown) => Promise<void>;
  return (plan) => fn(plan, { plan, runtime: {} });
}

/** Extract the actual `onDirtyChange={...}` handler passed to `<UniversalPreview>` in App.tsx. */
async function compileAppPreviewOnDirtyChange(previewDirtyRef: { current: boolean }): Promise<(dirty: boolean) => void> {
  const previewTag = APP.indexOf('<UniversalPreview');
  expect(previewTag).toBeGreaterThan(-1);
  const closeTag = APP.indexOf('/>', previewTag);
  expect(closeTag).toBeGreaterThan(previewTag);
  const jsx = APP.slice(previewTag, closeTag);
  const match = jsx.match(/onDirtyChange=\{\s*(\([\s\S]*?\}\s*)\}/);
  expect(match, 'App.tsx must wire onDirtyChange on <UniversalPreview>').not.toBeNull();
  const { code } = await transformWithOxc(`const handler = ${match![1]};`, 'preview-dirty-prop.ts');
  return new Function('previewDirtyRef', `${code}; return handler;`)(previewDirtyRef) as (dirty: boolean) => void;
}

describe('quit wiring guards', () => {
  it('can restore the minimized window before asking whether to discard edits', () => {
    expect(desktop.permissions).toContain('core:window:allow-unminimize');
  });

  it('onQuit in App.tsx is the guarded handleQuit, never a window close', () => {
    const line = APP.split('\n').find((l) => l.includes('onQuit={'));
    expect(line, 'App.tsx passes an onQuit prop').toBeDefined();
    expect(line).toContain('handleQuit');
    expect(line).not.toContain('close()');
  });

  it('handleQuit guards active work before and after prepareQuitApp and otherwise calls quitApp', () => {
    const at = APP.indexOf('const handleQuit =');
    expect(at).toBeGreaterThan(-1);
    const end = APP.indexOf('\n  useEffect(() => {\n    const onKeyDown =', at);
    const body = APP.slice(at, end);
    expect(body).toContain('hasActiveTransfers({');
    expect(body).toContain('cloudSyncingRef.current');
    expect(body).toContain('important: true');
    expect(body).toContain('transfer.crossProfile.transferInProgress');
    expect(body).toContain('prepareQuitApp()');
    expect(body).toContain('cancelPreparedQuit()');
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
  function formQuit() {
    const draft = new FormDraft();
    draft.interact();
    draft.update({ server: 'one' }, { settled: true, editing: true });
    const show = vi.fn(async () => undefined);
    const deps = {
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      setShowActivityLog: vi.fn(),
      formsGuardRef: { current: (include?: (version: symbol) => boolean) => draft.guard(include) },
      quitLocked: vi.fn(() => false),
      setFormsLocked: vi.fn(),
      setLockedRefusal: vi.fn(),
      getCurrentWindow: () => ({ isVisible: async () => false, show, unminimize: vi.fn(), setFocus: vi.fn() }),
      mayLeaveAccount: vi.fn(async () => true),
      prepareQuitApp: vi.fn(async () => undefined),
      cancelPreparedQuit: vi.fn(async () => undefined),
      quitApp: vi.fn(async () => undefined),
    };
    return { draft, deps, show };
  }

  it('reveals the tray window and asks only once before preparing, then respects Keep editing', async () => {
    const { deps, show } = formQuit();
    deps.mayLeaveAccount.mockResolvedValue(false);
    const quit = await compileHandleQuit(deps);
    await Promise.all([quit(), quit()]);
    expect(deps.mayLeaveAccount).toHaveBeenCalledTimes(1);
    expect(show).toHaveBeenCalledBefore(deps.mayLeaveAccount);
    expect(deps.prepareQuitApp).not.toHaveBeenCalled();
    deps.mayLeaveAccount.mockResolvedValue(true);
    await quit();
    expect(deps.mayLeaveAccount).toHaveBeenCalledTimes(2);
    expect(deps.quitApp).toHaveBeenCalledOnce();
  });

  it('refuses a locked window with a draft instead of awaiting an invisible question', async () => {
    const { deps } = formQuit();
    deps.quitLocked.mockReturnValue(true);
    await (await compileHandleQuit(deps))();
    expect(deps.prepareQuitApp).not.toHaveBeenCalled();
    expect(deps.mayLeaveAccount).not.toHaveBeenCalled();
    expect(deps.setShowActivityLog).toHaveBeenCalledWith(true);
    // The lock screen covers the toast: it says so itself.
    expect(deps.setLockedRefusal).toHaveBeenCalledWith('modalGuard.dirtyTitle');
    expect(APP.match(/lockFeedback=\{lockFeedback\}/g)).toHaveLength(2);
  });

  it('refuses while a server form is being saved, and asks nothing', async () => {
    const { deps } = formQuit();
    const saving = { ...deps, formsGuardRef: { current: () => 'busy' } };
    await (await compileHandleQuit(saving))();
    expect(deps.mayLeaveAccount).not.toHaveBeenCalled();
    expect(deps.prepareQuitApp).not.toHaveBeenCalled();
    expect(deps.quitApp).not.toHaveBeenCalled();
  });

  it('takes no edit in a server form from the last question on, until a quit that fails', async () => {
    const { deps } = formQuit();
    const seen: string[] = [];
    deps.setFormsLocked.mockImplementation((locked: boolean) => { seen.push(`locked ${locked}`); });
    deps.mayLeaveAccount.mockImplementation(async () => { seen.push('asked'); return true; });
    deps.prepareQuitApp.mockImplementation(async () => { seen.push('prepared'); });
    deps.quitApp.mockImplementationOnce(async () => { seen.push('quit'); });
    const quit = await compileHandleQuit(deps);
    await quit();
    expect(seen).toEqual(['asked', 'locked true', 'prepared', 'quit']);
    deps.quitApp.mockRejectedValueOnce(new Error('Active file transfer'));
    await (await compileHandleQuit({ ...deps, quitPendingRef: { current: false } }))();
    expect(seen[seen.length - 1]).toBe('locked false');
    expect(APP).toMatch(/\{\.\.\.\(formsLocked \? \{ inert: '' \} : \{\}\)\}>\s*<IntroHub/);
  });

  it.each([false, true])('cancels preparation for an edit during the wait, already dirty = %s', async dirty => {
    const { deps, draft } = formQuit();
    if (!dirty) draft.update({}, { settled: true, editing: true });
    deps.prepareQuitApp.mockImplementation(async () => {
      draft.update({ server: 'two' }, { settled: true, editing: true });
    });
    await (await compileHandleQuit(deps))();
    expect(deps.cancelPreparedQuit).toHaveBeenCalledOnce();
    expect(deps.quitApp).not.toHaveBeenCalled();
    expect(deps.mayLeaveAccount).toHaveBeenCalledTimes(dirty ? 1 : 0);
  });

  let root: Root | null = null;
  let host: HTMLDivElement | null = null;

  beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    tauriMocks.invoke.mockReset();
    tauriMocks.invoke.mockImplementation(async () => undefined);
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
    const prepareQuitApp = vi.fn(async () => undefined);
    const quitApp = vi.fn(async () => undefined);
    const setShowActivityLog = vi.fn();

    // Idle: prepareQuitApp + quitApp run once.
    const idleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      setShowActivityLog,
      prepareQuitApp,
      quitApp,
    });
    await idleQuit();
    expect(prepareQuitApp).toHaveBeenCalledTimes(1);
    expect(quitApp).toHaveBeenCalledTimes(1);
    expect(setShowActivityLog).not.toHaveBeenCalled();

    // Active transfer: neither prepareQuitApp nor quitApp is called.
    prepareQuitApp.mockClear();
    quitApp.mockClear();
    const busyQuit = await compileHandleQuit({
      activeTransferRef: { current: { id: 't1' } },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      setShowActivityLog,
      prepareQuitApp,
      quitApp,
    });
    await busyQuit();
    expect(prepareQuitApp).not.toHaveBeenCalled();
    expect(quitApp).not.toHaveBeenCalled();
    expect(setShowActivityLog).toHaveBeenCalledWith(true);

    // AeroCloud syncing: neither prepareQuitApp nor quitApp is called.
    prepareQuitApp.mockClear();
    quitApp.mockClear();
    setShowActivityLog.mockClear();
    const cloudQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: true,
      setShowActivityLog,
      prepareQuitApp,
      quitApp,
    });
    await cloudQuit();
    expect(prepareQuitApp).not.toHaveBeenCalled();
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
        prepareQuitApp: vi.fn(async () => {
          throw new Error('cloud_sync_in_progress');
        }),
        quitApp,
      });
      await backendBlockedQuit();
      expect(quitApp).not.toHaveBeenCalled();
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
      await handleQuit();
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
      await handleQuit();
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
      await handleQuit();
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
    await handleQuit();
    expect(quitApp).toHaveBeenCalledTimes(1);

    // Case 2: per-item retry on the restored entry, still queued as pending -> Quit refused.
    quitApp.mockClear();
    await act(async () => {
      queue.retryItem(restoredId);
    });
    expect(queue.getItemNow(restoredId)?.status).toBe('pending');
    expect(queue.getItemNow(restoredId)?.restored).toBe(false);
    await handleQuit();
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
      retriedIds = queue.retryAllFailed(() => true);
      expect(queue.getItemNow(failedRestoredId)?.restored).toBe(false);
      expect(queue.hasActiveTransfersNow()).toBe(true);
    });
    expect(retriedIds).toEqual([failedRestoredId]);
  });

  it('7AUFni: pending local_sync_run through the real command path refuses quit until settled (resolve & reject)', async () => {
    for (const outcome of ['resolve', 'reject'] as const) {
      const syncRunnerPendingRef = { current: null as Promise<void> | null };
      let resolveSync!: (report: Record<string, unknown>) => void;
      let rejectSync!: (err: Error) => void;
      const invoke = vi.fn((cmd: string) => {
        if (cmd === 'local_sync_run') {
          return new Promise((resolve, reject) => {
            resolveSync = resolve;
            rejectSync = reject;
          });
        }
        return Promise.resolve(undefined);
      });
      const runLocalSync = await compileLocalSyncExecutor({ syncRunnerPendingRef, invoke });
      const prepareQuitApp = vi.fn(async () => undefined);
      const quitApp = vi.fn(async () => undefined);
      const setShowActivityLog = vi.fn();
      const addToast = vi.fn();
      const unmountToast = await mountToastListener({
        showToastNotifications: false,
        addToast,
        addToastWithAction: vi.fn(),
      });
      try {
        const handleQuit = await compileHandleQuit({
          activeTransferRef: { current: null },
          batchOperationPendingRef: { current: null },
          transfersInFlightRef: { current: 0 },
          transferQueue: { hasActiveTransfersNow: () => false },
          cloudSyncing: false,
          syncRunnerPendingRef,
          setShowActivityLog,
          prepareQuitApp,
          quitApp,
        });

        const pendingSync = runLocalSync({
          pairKind: 'local-local',
          mode: 'sync',
          engine: 'local-delta',
          source: { kind: 'local', panelId: 'local', path: '/src' },
          destination: { kind: 'local', panelId: 'local2', path: '/dst' },
        });
        await Promise.resolve();
        expect(invoke).toHaveBeenCalledWith('local_sync_run', expect.any(Object));
        expect(syncRunnerPendingRef.current).not.toBeNull();

        await handleQuit();
        expect(prepareQuitApp).not.toHaveBeenCalled();
        expect(quitApp).not.toHaveBeenCalled();
        expect(setShowActivityLog).toHaveBeenCalledWith(true);
        expect(addToast).toHaveBeenCalledWith(
          'warning',
          'transfer.crossProfile.transferInProgress',
          undefined,
          undefined,
        );

        if (outcome === 'resolve') {
          resolveSync({
            status: 'ok',
            uploaded: 2,
            skipped: 0,
            errors: 0,
            elapsed_ms: 12,
            total_payload_bytes: 1024,
            bytes_on_wire: 512,
            savings_ratio: 0.5,
            error_messages: [],
          });
        } else {
          rejectSync(new Error('disk full'));
        }
        await pendingSync;
        expect(syncRunnerPendingRef.current).toBeNull();

        await handleQuit();
        expect(prepareQuitApp).toHaveBeenCalledTimes(1);
        expect(quitApp).toHaveBeenCalledTimes(1);
      } finally {
        unmountToast();
      }
    }
  });

  it('7AOOvA + 7AOzGJ + 7AKkGg + 7AU0a2: local copy started during a successful backend quit wait aborts quit and shows warning', async () => {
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
      currentLocalPathRef: { current: '/src' },
      currentLocalPath2Ref: { current: '/dst' },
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

    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      let resolvePrepare!: () => void;
      const prepareQuitApp = vi.fn(
        () => new Promise<void>((resolve) => { resolvePrepare = resolve; }),
      );
      const cancelPreparedQuit = vi.fn(async () => undefined);
      const quitApp = vi.fn(async () => undefined);
      const setShowActivityLog = vi.fn();
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef,
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        setShowActivityLog,
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      // Start Quit while idle: backend phase 1 waits on idle AeroCloud worker.
      const pendingQuit = handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      // Duplicate Quit click while phase 1 is pending is a no-op.
      await handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);

      // While backend waits, user starts a real local copy.
      const pendingCopy = transferLocal('copy');
      await Promise.resolve();
      expect(transfersInFlightRef.current).toBe(1);

      // Backend worker finishes draining and prepare_quit_app SUCCEEDS.
      resolvePrepare();
      await pendingQuit;

      // Post-wait recheck MUST catch the in-flight copy, cancel prepared quit,
      // surface the warning, and NEVER call quitApp().
      expect(cancelPreparedQuit).toHaveBeenCalledTimes(1);
      expect(quitApp).not.toHaveBeenCalled();
      expect(setShowActivityLog).toHaveBeenCalledWith(true);
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'transfer.crossProfile.transferInProgress',
        undefined,
        undefined,
      );

      // Once the copy finishes, Quit succeeds cleanly.
      resolveCopy();
      await pendingCopy;
      expect(transfersInFlightRef.current).toBe(0);
      prepareQuitApp.mockImplementation(async () => undefined);
      await handleQuit();
      expect(quitApp).toHaveBeenCalledTimes(1);
    } finally {
      unmountToast();
    }
  });

  it('7AU0a2 & 7AKkGg: queued upload started during a successful backend quit wait aborts quit', async () => {
    let queue!: ReturnType<typeof useTransferQueue>;
    const Probe = () => {
      queue = useTransferQueue();
      return null;
    };
    await act(async () => {
      root!.render(createElement(Probe));
    });

    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      let resolvePrepare!: () => void;
      const prepareQuitApp = vi.fn(
        () => new Promise<void>((resolve) => { resolvePrepare = resolve; }),
      );
      const cancelPreparedQuit = vi.fn(async () => undefined);
      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: queue,
        cloudSyncing: false,
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      const pendingQuit = handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);

      // A new upload is queued while backend waits for the AeroCloud worker.
      await act(async () => {
        queue.addItem('report.bin', '/remote/report.bin', 4096, 'upload');
      });
      expect(queue.hasActiveTransfersNow()).toBe(true);

      // Backend wait SUCCEEDS, yet post-wait check must abort quit.
      resolvePrepare();
      await pendingQuit;
      expect(cancelPreparedQuit).toHaveBeenCalledTimes(1);
      expect(quitApp).not.toHaveBeenCalled();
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

  it('7AUFns: unsaved preview edits refuse quit with dirty warning; clearing them allows quit', async () => {
    const previewDirtyRef = { current: true };
    const prepareQuitApp = vi.fn(async () => undefined);
    const quitApp = vi.fn(async () => undefined);
    const setShowActivityLog = vi.fn();
    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        previewDirtyRef,
        setShowActivityLog,
        prepareQuitApp,
        quitApp,
      });

      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();
      expect(setShowActivityLog).toHaveBeenCalledWith(true);
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );

      addToast.mockClear();
      previewDirtyRef.current = false;
      await handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      expect(quitApp).toHaveBeenCalledTimes(1);
      expect(addToast).not.toHaveBeenCalled();
    } finally {
      unmountToast();
    }
  });

  it('7AUFnq + 7AOzGS + 7AUFng + 7AU0a2: real ImageViewer -> UniversalPreview -> App.tsx onDirtyChange blocks quit both before and during a successful backend wait', async () => {
    const previewDirtyRef = { current: false };
    const appOnDirtyChange = await compileAppPreviewOnDirtyChange(previewDirtyRef);
    const file = {
      name: 'photo.png',
      path: '/local/photo.png',
      size: 1024,
      isRemote: false,
      blobUrl: 'data:image/png;base64,iVBORw0KGgo=',
    };

    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });

    const prevDecode = HTMLImageElement.prototype.decode;
    HTMLImageElement.prototype.decode = vi.fn(async () => undefined);
    try {
      await act(async () => {
        root!.render(
          createElement(UniversalPreview, {
            isOpen: true,
            file,
            onClose: vi.fn(),
            onDirtyChange: appOnDirtyChange,
          }),
        );
      });

      // Trigger real img onLoad so ImageViewer computes metadata and unlocks ImageEditor.
      const img = host!.querySelector('img') as HTMLImageElement | null;
      expect(img, 'real ImageViewer must render an <img>').not.toBeNull();
      Object.defineProperty(img!, 'naturalWidth', { value: 200, configurable: true });
      Object.defineProperty(img!, 'naturalHeight', { value: 120, configurable: true });
      await act(async () => {
        img!.dispatchEvent(new Event('load'));
      });

      // Enter real edit mode (still clean: no edit applied yet).
      const editBtn = host!.querySelector('button[title="preview.image.edit.editImage"]') as HTMLButtonElement | null;
      expect(editBtn, 'real ImageViewer edit button must be present').not.toBeNull();
      await act(async () => {
        editBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(false);

      // Sequence 1 (7AUFng / 7AOzGS / 7AU0a2): user starts Quit while clean
      // (already in edit mode!), edits the image DURING the backend wait, and
      // prepare_quit_app SUCCEEDS -> quit MUST cancel and show dirty warning!
      let resolvePrepare!: () => void;
      const prepareQuitApp = vi.fn(
        () => new Promise<void>((resolve) => { resolvePrepare = resolve; }),
      );
      const cancelPreparedQuit = vi.fn(async () => undefined);
      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        previewDirtyRef,
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      const pendingQuit = handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);

      // Real edit click inside ImageEditor while prepare_quit_app is pending.
      const rotateBtn = host!.querySelector('button[title="preview.image.edit.rotateCcw90Short"]') as HTMLButtonElement | null;
      expect(rotateBtn, 'real ImageEditor rotate button must be present').not.toBeNull();
      await act(async () => {
        rotateBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(true);

      resolvePrepare();
      await pendingQuit;
      expect(cancelPreparedQuit).toHaveBeenCalledTimes(1);
      expect(quitApp).not.toHaveBeenCalled();
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );

      // Sequence 2 (7AUFnq): while dirty, direct Quit is refused before backend wait.
      prepareQuitApp.mockClear();
      cancelPreparedQuit.mockClear();
      addToast.mockClear();
      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );

      // Sequence 3 (7AUFnq + 7AUFng clean control): reset/discard clears dirty
      // through real ImageViewer -> UniversalPreview -> App.tsx onDirtyChange,
      // and Quit now succeeds through prepareQuitApp -> quitApp.
      const resetBtn = host!.querySelector('button[title="preview.image.edit.resetAll"]') as HTMLButtonElement | null;
      expect(resetBtn, 'real ImageEditor reset button must be present').not.toBeNull();
      await act(async () => {
        resetBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(false);

      prepareQuitApp.mockImplementation(async () => undefined);
      await handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      expect(cancelPreparedQuit).not.toHaveBeenCalled();
      expect(quitApp).toHaveBeenCalledTimes(1);
    } finally {
      HTMLImageElement.prototype.decode = prevDecode;
      unmountToast();
    }
  });

  it('7AUFnl & 7AU0a_: real useDragAndDrop overlapping local drops keep quit blocked until the last copy settles', async () => {
    const localTransferCountRef = { current: 0 };
    const copyResolvers: Array<() => void> = [];
    tauriMocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === 'copy_local_file') {
        return new Promise<void>((resolve) => {
          copyResolvers.push(resolve);
        });
      }
      return Promise.resolve(undefined);
    });

    let dnd!: ReturnType<typeof useDragAndDrop>;
    const Probe = () => {
      dnd = useDragAndDrop({
        notify: { success: vi.fn(() => null), error: vi.fn(() => null) },
        humanLog: { logStart: () => 'log-1', logSuccess: vi.fn(), logError: vi.fn() },
        currentRemotePath: '/remote',
        currentLocalPath: '/src',
        currentLocalPath2: '/dst',
        loadRemoteFiles: vi.fn(async () => undefined),
        loadLocalFiles: vi.fn(async () => undefined),
        loadLocalFiles2: vi.fn(async () => undefined),
        localTransferCountRef,
      });
      return null;
    };
    await act(async () => {
      root!.render(createElement(Probe));
    });

    const prepareQuitApp = vi.fn(async () => undefined);
    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      localTransferCountRef,
      setShowActivityLog: vi.fn(),
      prepareQuitApp,
      quitApp,
    });

    const makeDragEvent = (ctrlKey: boolean) => ({
      preventDefault: vi.fn(),
      stopPropagation: vi.fn(),
      ctrlKey,
      dataTransfer: {
        setData: vi.fn(),
        effectAllowed: 'all',
        dropEffect: 'copy',
      },
    }) as unknown as React.DragEvent;

    const rowA = { name: 'folderA', path: '/src/folderA', is_dir: true };
    const rowB = { name: 'folderB', path: '/src/folderB', is_dir: true };

    // Drop #1: local -> local2 copy (held pending).
    await act(async () => {
      dnd.handleDragStart(makeDragEvent(true), rowA, 'local', new Set(['folderA']), [rowA, rowB]);
    });
    let drop1!: Promise<void>;
    await act(async () => {
      drop1 = dnd.handleDrop(makeDragEvent(true), '/dst', 'local2');
    });
    expect(copyResolvers).toHaveLength(1);
    expect(localTransferCountRef.current).toBe(1);
    await handleQuit();
    expect(prepareQuitApp).not.toHaveBeenCalled();
    expect(quitApp).not.toHaveBeenCalled();

    // Overlapping Drop #2 while Drop #1 is still in flight.
    await act(async () => {
      dnd.handleDragStart(makeDragEvent(true), rowB, 'local', new Set(['folderB']), [rowA, rowB]);
    });
    let drop2!: Promise<void>;
    await act(async () => {
      drop2 = dnd.handleDrop(makeDragEvent(true), '/dst', 'local2');
    });
    expect(copyResolvers).toHaveLength(2);
    expect(localTransferCountRef.current).toBe(2);

    // Drop #1 finishes FIRST: counter must stay 1 and Quit must STILL be refused!
    await act(async () => {
      copyResolvers[0]();
      await drop1;
    });
    expect(localTransferCountRef.current).toBe(1);
    await handleQuit();
    expect(prepareQuitApp).not.toHaveBeenCalled();
    expect(quitApp).not.toHaveBeenCalled();

    // Drop #2 finishes: counter reaches 0 and Quit now proceeds.
    await act(async () => {
      copyResolvers[1]();
      await drop2;
    });
    expect(localTransferCountRef.current).toBe(0);
    await handleQuit();
    expect(prepareQuitApp).toHaveBeenCalledTimes(1);
    expect(quitApp).toHaveBeenCalledTimes(1);
  });

  it('7AOzGS & 7AUFng: backend refusal while preview became dirty reports dirty warning', async () => {
    const previewDirtyRef = { current: false };
    const setShowActivityLog = vi.fn();
    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      let rejectPrepare!: (e: Error) => void;
      const prepareQuitApp = vi.fn(
        () => new Promise<void>((_res, rej) => { rejectPrepare = rej; }),
      );
      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        previewDirtyRef,
        setShowActivityLog,
        prepareQuitApp,
        quitApp,
      });

      const pending = handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      previewDirtyRef.current = true;
      rejectPrepare(new Error('cloud_sync_in_progress'));
      await pending;
      expect(quitApp).not.toHaveBeenCalled();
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

  it('cancels prepared quit if quitApp rejects after prepareQuitApp succeeds (no CloudSyncGuard leak)', async () => {
    const quitPendingRef = { current: false };
    const prepareQuitApp = vi.fn(async () => undefined);
    const cancelPreparedQuit = vi.fn(async () => undefined);
    const quitApp = vi.fn(async () => {
      throw new Error('ipc transport error');
    });
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    try {
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        quitPendingRef,
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      await handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      expect(quitApp).toHaveBeenCalledTimes(1);
      expect(cancelPreparedQuit).toHaveBeenCalledTimes(1);
      expect(quitPendingRef.current).toBe(false);
    } finally {
      errorSpy.mockRestore();
    }
  });

  it('7AWzYY: unsaved DevTools CodeEditor edits block File > Quit until saved or reverted', async () => {
    const prevResizeObserver = (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver;
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
    const devToolsDirtyRef = { current: false };
    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });
    try {
      const quitPendingRef = { current: false };
      const prepareQuitApp = vi.fn(async () => undefined);
      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        devToolsDirtyRef,
        quitPendingRef,
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        quitApp,
      });

      const onSave = vi.fn(async () => undefined);
      await act(async () => {
        root!.render(
          createElement(CodeEditor, {
            file: {
              name: 'app.ts',
              path: '/src/app.ts',
              content: 'const x = 1;',
              mimeType: 'text/typescript',
              size: 12,
              isRemote: false,
            },
            onSave,
            onClose: vi.fn(),
            onDirtyChange: (dirty: boolean) => {
              devToolsDirtyRef.current = dirty;
            },
          }),
        );
        await Promise.resolve();
      });

      // Clean editor allows quit (and keeps quitPendingRef locked until exit).
      expect(devToolsDirtyRef.current).toBe(false);
      await handleQuit();
      expect(quitApp).toHaveBeenCalledTimes(1);
      expect(quitPendingRef.current).toBe(true);

      // Reset simulated process-exit lock for the next scenario in this test.
      quitPendingRef.current = false;
      // Typing into the editor marks DevTools dirty and refuses File > Quit.
      quitApp.mockClear();
      prepareQuitApp.mockClear();
      const textarea = host!.querySelector('[data-testid="mock-monaco-editor"]') as HTMLTextAreaElement | null;
      expect(textarea).not.toBeNull();
      await act(async () => {
        const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set;
        setter?.call(textarea, 'const x = 2; // unsaved');
        textarea!.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(devToolsDirtyRef.current).toBe(true);

      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );

      // Saving clears the dirty flag and allows File > Quit again.
      const saveBtn = Array.from(host!.querySelectorAll('button')).find(
        (b) => b.textContent?.includes('devtools.editorPanel.save'),
      ) as HTMLButtonElement | undefined;
      expect(saveBtn).toBeDefined();
      await act(async () => {
        saveBtn!.click();
        await Promise.resolve();
      });
      expect(onSave).toHaveBeenCalledWith('const x = 2; // unsaved');
      expect(devToolsDirtyRef.current).toBe(false);

      await handleQuit();
      expect(quitApp).toHaveBeenCalledTimes(1);
    } finally {
      unmountToast();
      (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver = prevResizeObserver;
    }
  });

  it('7AXqT1: typing in CodeEditor while onSave is pending keeps dirty state true and blocks File > Quit', async () => {
    const prevResizeObserver = (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver;
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
    const devToolsDirtyRef = { current: false };
    try {
      const quitPendingRef = { current: false };
      const prepareQuitApp = vi.fn(async () => undefined);
      const quitApp = vi.fn(async () => undefined);
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        devToolsDirtyRef,
        quitPendingRef,
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        quitApp,
      });

      let resolveFirstSave!: () => void;
      let saveCall = 0;
      const onSave = vi.fn(() => {
        saveCall += 1;
        if (saveCall === 1) {
          return new Promise<void>((resolve) => {
            resolveFirstSave = resolve;
          });
        }
        return Promise.resolve();
      });

      await act(async () => {
        root!.render(
          createElement(CodeEditor, {
            file: {
              name: 'app.ts',
              path: '/src/app.ts',
              content: 'v1',
              mimeType: 'text/typescript',
              size: 2,
              isRemote: false,
            },
            onSave,
            onClose: vi.fn(),
            onDirtyChange: (dirty: boolean) => {
              devToolsDirtyRef.current = dirty;
            },
          }),
        );
        await Promise.resolve();
      });

      const textarea = host!.querySelector('[data-testid="mock-monaco-editor"]') as HTMLTextAreaElement;
      const setEditorValue = (next: string) => {
        const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set;
        setter?.call(textarea, next);
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
      };

      // Edit to v2 and start saving (kept pending).
      await act(async () => {
        setEditorValue('v2');
      });
      const saveBtn = Array.from(host!.querySelectorAll('button')).find(
        (b) => b.textContent?.includes('devtools.editorPanel.save'),
      ) as HTMLButtonElement;
      await act(async () => {
        saveBtn.click();
      });
      expect(onSave).toHaveBeenCalledWith('v2');

      // Type v3 WHILE save of v2 is still pending.
      await act(async () => {
        setEditorValue('v3-newer');
      });
      // Finish saving v2: v3-newer is NOT saved yet, so dirty must stay true!
      await act(async () => {
        resolveFirstSave();
        await Promise.resolve();
      });
      expect(devToolsDirtyRef.current).toBe(true);

      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();

      // Saving v3-newer now clears dirty and allows File > Quit.
      const saveBtn2 = Array.from(host!.querySelectorAll('button')).find(
        (b) => b.textContent?.includes('devtools.editorPanel.save'),
      ) as HTMLButtonElement;
      await act(async () => {
        saveBtn2.click();
        await Promise.resolve();
      });
      expect(onSave).toHaveBeenCalledWith('v3-newer');
      expect(devToolsDirtyRef.current).toBe(false);

      await handleQuit();
      expect(quitApp).toHaveBeenCalledTimes(1);
    } finally {
      (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver = prevResizeObserver;
    }
  });

  it('7AWzYd: AeroSync Sync-tab local_sync_run refuses File > Quit while pending and allows it after settlement', async () => {
    const aeroSyncBusyRef = { current: false };
    let resolveLocalSync!: (report: Record<string, unknown>) => void;
    tauriMocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === 'local_sync_run') {
        return new Promise((resolve) => {
          resolveLocalSync = resolve;
        });
      }
      return Promise.resolve(undefined);
    });

    const prepareQuitApp = vi.fn(async () => undefined);
    const quitApp = vi.fn(async () => undefined);
    const handleQuit = await compileHandleQuit({
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      aeroSyncBusyRef,
      setShowActivityLog: vi.fn(),
      prepareQuitApp,
      quitApp,
    });

    await act(async () => {
      root!.render(
        createElement(SyncTabContent, {
          initialSource: '/local/src',
          initialDestination: '/local/dst',
          pairKind: 'local-local',
          onRunningChange: (running: boolean) => {
            aeroSyncBusyRef.current = running;
          },
        }),
      );
    });

    const startBtn = Array.from(host!.querySelectorAll('button')).find(
      (b) => b.textContent?.includes('aerosync.sync.start'),
    ) as HTMLButtonElement | undefined;
    expect(startBtn).toBeDefined();

    // Start local_sync_run and keep it pending.
    await act(async () => {
      startBtn!.click();
    });
    expect(tauriMocks.invoke).toHaveBeenCalledWith('local_sync_run', expect.any(Object));
    expect(aeroSyncBusyRef.current).toBe(true);

    // Quit must be refused while local_sync_run is pending.
    await handleQuit();
    expect(prepareQuitApp).not.toHaveBeenCalled();
    expect(quitApp).not.toHaveBeenCalled();

    // Settle local_sync_run -> aeroSyncBusyRef clears -> Quit proceeds.
    await act(async () => {
      resolveLocalSync({
        status: 'ok',
        uploaded: 1,
        skipped: 0,
        errors: 0,
        elapsed_ms: 10,
        total_payload_bytes: 100,
        bytes_on_wire: 50,
        savings_ratio: 0.5,
        error_messages: [],
      });
      await Promise.resolve();
    });
    expect(aeroSyncBusyRef.current).toBe(false);

    await handleQuit();
    expect(prepareQuitApp).toHaveBeenCalledTimes(1);
    expect(quitApp).toHaveBeenCalledTimes(1);
  });

  it('7AUFng: editing in ImageViewer is locked while quitApp() awaits mount teardown and unlocks if quit aborts', async () => {
    const previewDirtyRef = { current: false };
    const quitPendingRef = { current: false };
    const appOnDirtyChange = await compileAppPreviewOnDirtyChange(previewDirtyRef);
    const file = {
      name: 'photo.png',
      path: '/local/photo.png',
      size: 1024,
      isRemote: false,
      blobUrl: 'data:image/png;base64,iVBORw0KGgo=',
    };

    // Confirm App.tsx wires both editingLocked and isEditingLocked to UniversalPreview.
    const previewIdx = APP.indexOf('<UniversalPreview');
    expect(previewIdx).toBeGreaterThan(-1);
    const previewBlock = APP.slice(previewIdx, previewIdx + 700);
    expect(previewBlock).toContain('editingLocked={quitPending}');
    expect(previewBlock).toContain('isEditingLocked={() => quitPendingRef.current}');

    let lockedState = false;
    const renderPreview = () =>
      createElement(UniversalPreview, {
        isOpen: true,
        file,
        onClose: vi.fn(),
        onDirtyChange: appOnDirtyChange,
        editingLocked: lockedState,
        isEditingLocked: () => quitPendingRef.current,
      });

    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });

    const prevDecode = HTMLImageElement.prototype.decode;
    HTMLImageElement.prototype.decode = vi.fn(async () => undefined);
    try {
      await act(async () => {
        root!.render(renderPreview());
      });

      const img = host!.querySelector('img') as HTMLImageElement | null;
      expect(img).not.toBeNull();
      Object.defineProperty(img!, 'naturalWidth', { value: 200, configurable: true });
      Object.defineProperty(img!, 'naturalHeight', { value: 120, configurable: true });
      await act(async () => {
        img!.dispatchEvent(new Event('load'));
      });

      // Enter edit mode while clean (dirty === false).
      const editBtn = host!.querySelector('[data-image-edit-toggle]') as HTMLButtonElement | null;
      expect(editBtn).not.toBeNull();
      await act(async () => {
        editBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(false);

      // Greptile 7AYXfD: ImageEditor root (`data-image-editor-shell`) must stay
      // a direct flex child of the overflow-hidden preview row with its own
      // `overflow-y-auto shrink-0` so lower controls remain scrollable on short
      // windows in both unlocked and locked states.
      const shell = host!.querySelector('[data-image-editor-shell]') as HTMLElement | null;
      expect(shell).not.toBeNull();
      expect(shell!.className).toContain('overflow-y-auto');
      expect(shell!.className).toContain('shrink-0');
      expect(shell!.parentElement?.className).toContain('flex');
      expect(shell!.parentElement?.className).toContain('overflow-hidden');

      const rotateBtn = host!.querySelector('button[title="preview.image.edit.rotateCcw90Short"]') as HTMLButtonElement | null;
      expect(rotateBtn).not.toBeNull();

      // CodeRabbit review 6213152952 (1598): before the React `editingLocked`
      // prop even re-renders, raising `quitPendingRef.current = true` must
      // synchronously reject edits through `isEditingLocked()`.
      quitPendingRef.current = true;
      await act(async () => {
        rotateBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(false);
      quitPendingRef.current = false;

      // Prepare succeeds immediately; quitApp() stays pending (simulating slow mount teardown).
      let rejectQuit!: (err: Error) => void;
      const prepareQuitApp = vi.fn(async () => undefined);
      const cancelPreparedQuit = vi.fn(async () => undefined);
      const quitApp = vi.fn(
        () => new Promise<void>((_, reject) => { rejectQuit = reject; }),
      );
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        previewDirtyRef,
        quitPendingRef,
        setQuitPending: (v: boolean) => {
          lockedState = v;
          root!.render(renderPreview());
        },
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      let pendingQuit!: Promise<void>;
      await act(async () => {
        pendingQuit = handleQuit();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      expect(quitApp).toHaveBeenCalledTimes(1);
      expect(quitPendingRef.current).toBe(true);
      expect(lockedState).toBe(true);

      // While quitApp() is pending, the editor shell keeps pointer access for
      // scrolling (no pointer-events-none on shell), disables controls via
      // fieldset, and refuses edit clicks (review 6213921265, ImageEditor:287).
      expect(shell?.getAttribute('aria-disabled')).toBe('true');
      expect(shell?.className).toContain('overflow-y-auto');
      expect(shell?.className).not.toContain('pointer-events-none');
      const controlsFieldset = host!.querySelector('[data-image-editor-controls]') as HTMLFieldSetElement | null;
      expect(controlsFieldset?.disabled).toBe(true);
      expect(rotateBtn!.matches(':disabled')).toBe(true);
      // Verify the locked scroll shell still accepts scroll interaction.
      shell!.scrollTop = 48;
      shell!.dispatchEvent(new Event('scroll', { bubbles: false }));
      expect(shell!.scrollTop).toBe(48);
      await act(async () => {
        rotateBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(false);

      // If mount teardown fails, quitApp() rejects and unlocks the editor.
      const errSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
      try {
        await act(async () => {
          rejectQuit(new Error('Mount m1 did not exit in time'));
          await pendingQuit;
        });
      } finally {
        errSpy.mockRestore();
      }
      expect(quitPendingRef.current).toBe(false);
      expect(lockedState).toBe(false);
      expect(shell?.getAttribute('aria-disabled')).toBeNull();
      expect(shell?.className).toContain('overflow-y-auto');

      // Now that quit aborted, editing works again and marks previewDirtyRef=true,
      // which blocks the next File > Quit with the dirty-edits warning.
      await act(async () => {
        rotateBtn!.click();
      });
      expect(previewDirtyRef.current).toBe(true);

      prepareQuitApp.mockClear();
      quitApp.mockClear();
      addToast.mockClear();
      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );
    } finally {
      HTMLImageElement.prototype.decode = prevDecode;
      unmountToast();
    }
  });

  it('CodeRabbit review 6213152952 (App.tsx:24132): DevTools CodeEditor rejects edits while quitApp() is pending and unlocks on abort', async () => {
    const devToolsIdx = APP.indexOf('<DevToolsV2');
    expect(devToolsIdx).toBeGreaterThan(-1);
    const devToolsBlock = APP.slice(devToolsIdx, devToolsIdx + 1200);
    expect(devToolsBlock).toContain('editingLocked={quitPending}');
    expect(devToolsBlock).toContain('isEditingLocked={() => quitPendingRef.current}');

    const prevResizeObserver = (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver;
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };

    const devToolsDirtyRef = { current: false };
    const quitPendingRef = { current: false };
    let lockedState = false;
    const file = {
      name: 'notes.ts',
      path: '/local/notes.ts',
      content: 'const a = 1;',
      language: 'typescript',
      mimeType: 'text/typescript',
      size: 12,
      isRemote: false,
    };
    const renderEditor = () =>
      createElement(CodeEditor, {
        file,
        onSave: vi.fn(async () => undefined),
        onClose: vi.fn(),
        onDirtyChange: (dirty: boolean) => {
          devToolsDirtyRef.current = dirty;
        },
        editingLocked: lockedState,
        isEditingLocked: () => quitPendingRef.current,
      });

    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });

    try {
      await act(async () => {
        root!.render(renderEditor());
        await Promise.resolve();
      });

      const textarea = host!.querySelector('[data-testid="mock-monaco-editor"]') as HTMLTextAreaElement | null;
      expect(textarea).not.toBeNull();
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set;

      // Start quit with deferred quitApp() simulating mount teardown.
      let rejectQuit!: (err: Error) => void;
      const prepareQuitApp = vi.fn(async () => undefined);
      const cancelPreparedQuit = vi.fn(async () => undefined);
      const quitApp = vi.fn(
        () => new Promise<void>((_, reject) => { rejectQuit = reject; }),
      );
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        devToolsDirtyRef,
        quitPendingRef,
        setQuitPending: (v: boolean) => {
          lockedState = v;
          root!.render(renderEditor());
        },
        setShowActivityLog: vi.fn(),
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      // Synchronous pre-render check: setting quitPendingRef blocks edits immediately.
      quitPendingRef.current = true;
      await act(async () => {
        setter?.call(textarea, 'const a = 999;');
        textarea!.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(devToolsDirtyRef.current).toBe(false);
      quitPendingRef.current = false;

      let pendingQuit!: Promise<void>;
      await act(async () => {
        pendingQuit = handleQuit();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(quitApp).toHaveBeenCalledTimes(1);
      expect(lockedState).toBe(true);

      // Typing while quitApp() is pending must be rejected (buffer stays clean).
      await act(async () => {
        setter?.call(textarea, 'const a = 2; // lost on exit');
        textarea!.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(devToolsDirtyRef.current).toBe(false);

      // Abort quit -> unlocks editor -> typing now marks dirty and blocks next Quit.
      const errSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
      try {
        await act(async () => {
          rejectQuit(new Error('Mount teardown failed'));
          await pendingQuit;
        });
      } finally {
        errSpy.mockRestore();
      }
      expect(lockedState).toBe(false);
      expect(quitPendingRef.current).toBe(false);

      await act(async () => {
        setter?.call(textarea, 'const a = 3; // kept');
        textarea!.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(devToolsDirtyRef.current).toBe(true);

      prepareQuitApp.mockClear();
      quitApp.mockClear();
      addToast.mockClear();
      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'modalGuard.dirtyTitle',
        undefined,
        undefined,
      );
    } finally {
      unmountToast();
      (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver = prevResizeObserver;
    }
  });

  it('7AaEWv & 7AaEWx & review 6213921265 (App.tsx:24134): CodeEditor preserves file switches and editor-reload while quit-locked, reverts typed edits, and stays locked after quitApp resolves', async () => {
    const prevResizeObserver = (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver;
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };

    const devToolsDirtyRef = { current: false };
    const quitPendingRef = { current: false };
    let lockedState = false;
    let currentFile = {
      name: 'a.ts',
      path: '/local/a.ts',
      content: 'const fileA = 1;',
      language: 'typescript',
      mimeType: 'text/typescript',
      size: 16,
      isRemote: false,
    };
    const onSave = vi.fn(async (_content: string) => undefined);
    const renderEditor = () =>
      createElement(CodeEditor, {
        file: currentFile,
        onSave,
        onClose: vi.fn(),
        onDirtyChange: (dirty: boolean) => {
          devToolsDirtyRef.current = dirty;
        },
        editingLocked: lockedState,
        isEditingLocked: () => quitPendingRef.current,
      });

    try {
      await act(async () => {
        root!.render(renderEditor());
        await Promise.resolve();
      });

      const textarea = host!.querySelector('[data-testid="mock-monaco-editor"]') as HTMLTextAreaElement;
      expect(textarea).not.toBeNull();
      expect(textarea.value).toBe('const fileA = 1;');
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set;

      // Enter quit lock (simulating pending quit).
      quitPendingRef.current = true;
      lockedState = true;
      await act(async () => {
        root!.render(renderEditor());
        await Promise.resolve();
      });

      // 7AaEWv: switch to file B while quit-locked -> buffer and baseline must
      // become B (never reverted to A), and dirty remains false.
      currentFile = {
        name: 'b.ts',
        path: '/local/b.ts',
        content: 'const fileB = 2;',
        language: 'typescript',
        mimeType: 'text/typescript',
        size: 16,
        isRemote: false,
      };
      await act(async () => {
        root!.render(renderEditor());
        await Promise.resolve();
      });
      expect(textarea.value).toBe('const fileB = 2;');
      expect(devToolsDirtyRef.current).toBe(false);

      // Typing while still locked must revert to B's baseline (not A).
      await act(async () => {
        setter?.call(textarea, 'const typed = 999;');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(textarea.value).toBe('const fileB = 2;');
      expect(devToolsDirtyRef.current).toBe(false);

      // 7AaEWx: editor-reload while locked must update BOTH buffer and baseline
      // cleanly, keep dirty=false, and subsequent typed edits revert to the
      // reloaded text.
      await act(async () => {
        window.dispatchEvent(
          new CustomEvent('editor-reload', {
            detail: { path: '/local/b.ts', content: 'const fileBReloaded = 3;' },
          }),
        );
        await Promise.resolve();
      });
      expect(textarea.value).toBe('const fileBReloaded = 3;');
      expect(devToolsDirtyRef.current).toBe(false);

      await act(async () => {
        setter?.call(textarea, 'const typedAfterReload = 4;');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(textarea.value).toBe('const fileBReloaded = 3;');
      expect(devToolsDirtyRef.current).toBe(false);

      // 7Aa1RB: switching from a dirty file A to another file B whose initial
      // content matches A's initial content must reset Monaco's buffer to B's
      // content (not leave A's unsaved edits visible while marking clean).
      quitPendingRef.current = false;
      lockedState = false;
      currentFile = {
        name: 'same-a.ts',
        path: '/local/same-a.ts',
        content: 'const shared = 1;',
        language: 'typescript',
        mimeType: 'text/typescript',
        size: 17,
        isRemote: false,
      };
      await act(async () => {
        root!.render(renderEditor());
        await Promise.resolve();
      });
      expect(textarea.value).toBe('const shared = 1;');
      await act(async () => {
        setter?.call(textarea, 'const unsavedFromA = 99;');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(textarea.value).toBe('const unsavedFromA = 99;');
      expect(devToolsDirtyRef.current).toBe(true);

      currentFile = {
        name: 'same-b.ts',
        path: '/local/same-b.ts',
        content: 'const shared = 1;',
        language: 'typescript',
        mimeType: 'text/typescript',
        size: 17,
        isRemote: false,
      };
      await act(async () => {
        root!.render(renderEditor());
        await Promise.resolve();
      });
      expect(textarea.value).toBe('const shared = 1;');
      expect(devToolsDirtyRef.current).toBe(false);

      // review 6213921265 (App.tsx:24134): after quitApp() resolves cleanly,
      // handleQuit must keep quitPendingRef and lockedState true until exit so
      // edits attempted in the pre-exit gap are still rejected.
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef: { current: 0 },
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        devToolsDirtyRef,
        quitPendingRef,
        setQuitPending: (v: boolean) => {
          lockedState = v;
          root!.render(renderEditor());
        },
        setShowActivityLog: vi.fn(),
        prepareQuitApp: vi.fn(async () => undefined),
        cancelPreparedQuit: vi.fn(async () => undefined),
        quitApp: vi.fn(async () => undefined),
      });
      await act(async () => {
        await handleQuit();
      });
      expect(quitPendingRef.current).toBe(true);
      expect(lockedState).toBe(true);

      await act(async () => {
        setter?.call(textarea, 'const gapEditLost = 5;');
        textarea.dispatchEvent(new Event('input', { bubbles: true }));
      });
      expect(textarea.value).toBe('const shared = 1;');
      expect(devToolsDirtyRef.current).toBe(false);
    } finally {
      (globalThis as unknown as { ResizeObserver?: unknown }).ResizeObserver = prevResizeObserver;
    }
  });

  it('7AWzYf & review 6210811819 outside-diff: pending clipboard local cut/paste rename_local_file blocks quit both immediately and across prepareQuitApp', async () => {
    // Compile real `withTransferGeneration` and the real `renameLocalPasted`
    // wrapper from App.tsx and hold `invoke('rename_local_file', ...)` pending
    // through real compiled `handleQuit` decisions.
    const genStart = APP.indexOf('  const withTransferGeneration =');
    const genEnd = APP.indexOf('\n  // Staged Start (the effect below)', genStart);
    expect(genStart).toBeGreaterThan(-1);
    expect(genEnd).toBeGreaterThan(genStart);

    const cutStart = APP.indexOf('        const renameLocalPasted = withTransferGeneration(');
    expect(cutStart).toBeGreaterThan(-1);
    const cutEnd = APP.indexOf('        });', cutStart) + '        });'.length;
    expect(cutEnd).toBeGreaterThan(cutStart);

    const { code } = await transformWithOxc(
      `${APP.slice(genStart, genEnd)}\n${APP.slice(cutStart, cutEnd)}\nreturn renameLocalPasted;`,
      'rename-local-pasted.ts',
    );

    const transfersInFlightRef = { current: 0 };
    const batchGenerationRef = { current: 0 };
    const quitPendingRef = { current: false };
    const resolvers: Array<() => void> = [];
    const invoke = vi.fn(
      (_cmd: string, _args: Record<string, unknown>) =>
        new Promise<void>((resolve) => {
          resolvers.push(resolve);
        }),
    );
    const renameLocalPasted = new Function(
      'transfersInFlightRef',
      'batchGenerationRef',
      'invoke',
      code,
    )(
      transfersInFlightRef,
      batchGenerationRef,
      invoke,
    ) as (from: string, to: string) => Promise<void>;

    const setShowActivityLog = vi.fn();
    const prepareQuitApp = vi.fn<() => Promise<void>>(async () => undefined);
    const cancelPreparedQuit = vi.fn<() => Promise<void>>(async () => undefined);
    const quitApp = vi.fn<() => Promise<void>>(async () => undefined);
    const addToast = vi.fn();
    const unmountToast = await mountToastListener({
      showToastNotifications: false,
      addToast,
      addToastWithAction: vi.fn(),
    });

    try {
      const handleQuit = await compileHandleQuit({
        activeTransferRef: { current: null },
        batchOperationPendingRef: { current: null },
        transfersInFlightRef,
        transferQueue: { hasActiveTransfersNow: () => false },
        cloudSyncing: false,
        quitPendingRef,
        setShowActivityLog,
        prepareQuitApp,
        cancelPreparedQuit,
        quitApp,
      });

      // Phase 1: hold `rename_local_file` pending -> File > Quit must be refused.
      const pendingRename1 = renameLocalPasted('/src/a.bin', '/dst/a.bin');
      expect(invoke).toHaveBeenCalledWith('rename_local_file', {
        from: '/src/a.bin',
        to: '/dst/a.bin',
        overwrite: false,
      });
      expect(transfersInFlightRef.current).toBe(1);

      await handleQuit();
      expect(prepareQuitApp).not.toHaveBeenCalled();
      expect(quitApp).not.toHaveBeenCalled();
      expect(setShowActivityLog).toHaveBeenCalledWith(true);
      expect(addToast).toHaveBeenCalledWith(
        'warning',
        'transfer.crossProfile.transferInProgress',
        undefined,
        undefined,
      );

      // Resolve the rename -> transfersInFlightRef returns to 0.
      resolvers.shift()!();
      await pendingRename1;
      expect(transfersInFlightRef.current).toBe(0);

      // Phase 2: a local cut/paste rename starts while prepareQuitApp() is pending
      // -> post-wait recheck cancels prepared quit and never calls quitApp().
      let resolvePrepare!: () => void;
      prepareQuitApp.mockImplementationOnce(
        () => new Promise<void>((resolve) => { resolvePrepare = resolve; }),
      );
      addToast.mockClear();
      const pendingQuit = handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);

      const pendingRename2 = renameLocalPasted('/src/b.bin', '/dst/b.bin');
      expect(transfersInFlightRef.current).toBe(1);

      resolvePrepare();
      await pendingQuit;
      expect(cancelPreparedQuit).toHaveBeenCalledTimes(1);
      expect(quitApp).not.toHaveBeenCalled();

      // Finish the second rename -> Quit now proceeds cleanly.
      resolvers.shift()!();
      await pendingRename2;
      expect(transfersInFlightRef.current).toBe(0);

      prepareQuitApp.mockClear();
      await handleQuit();
      expect(prepareQuitApp).toHaveBeenCalledTimes(1);
      expect(quitApp).toHaveBeenCalledTimes(1);

      // Paste and OS-drop loops still guard against starting new items during quit.
      expect(APP).toContain('const pasteStopped = () => stopCountRef.current !== stops || quitPendingRef.current;');
      const dropIdx = APP.indexOf("webview.onDragDropEvent(async (event) => {");
      expect(dropIdx).toBeGreaterThan(-1);
      const dropSnippet = APP.slice(dropIdx, dropIdx + 1400);
      expect(dropSnippet).toContain('if (quitPendingRef.current) return;');
      expect(dropSnippet).toContain('if (stopCountRef.current !== stops || quitPendingRef.current) break;');
    } finally {
      unmountToast();
    }
  });

  it('Greptile P1 7Aom0X: native menu and tray Quit route through handleQuit editor lock and abort when an edit arrives during cleanup wait', async () => {
    // Wiring check: App.tsx listens to `native-quit-request`, gates
    // `handleQuit()` on `accepted` (mutual exclusion with backend fallback),
    // and surfaces refusals even when hidden to tray.
    const listenerAt = APP.indexOf("useTauriListener<number>('native-quit-request'");
    expect(listenerAt).toBeGreaterThan(-1);
    const listenerSnippet = APP.slice(listenerAt, listenerAt + 320);
    expect(listenerSnippet).toContain('ackNativeQuitRequest(event.payload)');
    expect(listenerSnippet).toContain('if (accepted)');
    expect(listenerSnippet).toContain('void handleQuit();');

    // Behavioral check: simulate a native Quit arriving while editor is clean,
    // then an edit dirtying the editor while `prepareQuitApp` is waiting ->
    // `handleQuit` must cancel prepared quit, unlock editors, and NOT exit.
    const devToolsDirtyRef = { current: false };
    const previewDirtyRef = { current: false };
    const quitPendingRef = { current: false };
    const setQuitPending = vi.fn((v: boolean) => { quitPendingRef.current = v; });
    const setShowActivityLog = vi.fn();
    const prepareQuitApp = vi.fn();
    const cancelPreparedQuit = vi.fn(async () => undefined);
    const quitApp = vi.fn(async () => undefined);
    const ackNativeQuitRequest = vi.fn(async (_id: number) => true);

    let resolvePrepare!: () => void;
    prepareQuitApp.mockImplementationOnce(
      () => new Promise<void>((resolve) => { resolvePrepare = resolve; }),
    );

    const handleQuit = await compileHandleQuit({
      quitPendingRef,
      setQuitPending,
      previewDirtyRef,
      devToolsDirtyRef,
      activeTransferRef: { current: null },
      batchOperationPendingRef: { current: null },
      transfersInFlightRef: { current: 0 },
      transferQueue: { hasActiveTransfersNow: () => false },
      cloudSyncing: false,
      setShowActivityLog,
      prepareQuitApp,
      cancelPreparedQuit,
      quitApp,
    });

    // Late ACK (backend already timed out and took fallback) -> must NOT invoke handleQuit().
    ackNativeQuitRequest.mockResolvedValueOnce(false);
    if (await ackNativeQuitRequest(41)) {
      await handleQuit();
    }
    expect(prepareQuitApp).not.toHaveBeenCalled();

    // Timely ACK -> runs handleQuit() with editor lock + post-wait dirty recheck.
    ackNativeQuitRequest.mockResolvedValueOnce(true);
    const accepted = await ackNativeQuitRequest(42);
    expect(accepted).toBe(true);
    const pendingNativeQuit = handleQuit();
    expect(quitPendingRef.current).toBe(true);
    expect(setQuitPending).toHaveBeenCalledWith(true);
    expect(prepareQuitApp).toHaveBeenCalledTimes(1);

    // An edit lands while backend cleanup wait is in flight.
    devToolsDirtyRef.current = true;
    resolvePrepare();
    await pendingNativeQuit;

    expect(cancelPreparedQuit).toHaveBeenCalledTimes(1);
    expect(quitApp).not.toHaveBeenCalled();
    expect(quitPendingRef.current).toBe(false);
  });
});
