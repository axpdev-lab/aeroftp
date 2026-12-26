// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement, useCallback, useEffect, useRef } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { transformWithOxc } from 'vite';
import { afterEach, describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { isGvfsMtpPath } from '../utils/gvfsMtpMount';
import { useLatestCallback } from '../hooks/useLatestCallback';
import { localFolderHere, localRootOf, systemRoot } from '../utils/localStartFolder';

/**
 * Which local folder a tab opens on, when the saved one is not of this
 * computer or is gone (tracker row 126).
 *
 * Windows logged "Path must be absolute": a profile or the settings can carry
 * a Linux folder, and a start-up whose saved folder failed left the panel with
 * no folder, which opened as '/'. This runs App's own code for the three, on a
 * backend that refuses a path as `validate_path` does on Windows.
 */

/** App's source from `from` up to `to`. */
function section(from: string, to: string) {
  const start = app.indexOf(from);
  const end = app.indexOf(to, start + 1);
  if (start < 0 || end < 0) throw new Error(`Missing App section: ${from}`);
  return app.slice(start, end);
}

const startUp = section('  useEffect(() => {\n    // Guard: only run once: loadLocalFiles deps', '\n  // Reload local files when showHiddenFiles');
const show = section('  const showLocalFolder =', '\n  // AeroFile toggle:');
const settle = section('  const settleLocalFolder =', '\n  // `localOnly` leaves');
const connect = section('  const safeChangeLocalDirectory =', '\n  // Handle sync nav dialog actions');

const { code } = await transformWithOxc(`function Panel(props) {
  const { settings, loadLocalFiles, currentLocalPath, currentLocalPathRef, loadLocalPendingRef, loadLocalWaitersRef, loadLocalCallIdRef, loadLocalNavigationRef, api } = props;
  const localFilesInitStarted = useRef(false);
  const localFilesInitDone = useRef(false);
  const SETTINGS_KEY = 'settings';
  const secureGetWithFallback = async () => { await props.settingsRead(); return settings; };
  const setLocalFilesBootstrapped = () => {};
  const signalAppReady = props.ready;
  const { humanLog, addRecentPath, notify, t, rememberLastFolder, updateAppSettings, setIsTrashView } = props;
${startUp}
${show}
${settle}
${connect}
  api.show = showLocalFolder;
  api.connect = safeChangeLocalDirectory;
  return null;
}`, 'local-folder-fallback.ts');

const HOME = 'C:\\Users\\me';
const answers = { home: async () => HOME, downloads: async () => `${HOME}\\Downloads`, settings: async () => {} };
/** What the system answers, which a test may replace. */
const system: typeof answers = { ...answers };
const Panel = new Function('useCallback', 'useEffect', 'useRef', 'homeDir', 'downloadDir', 'localFolderHere', 'localRootOf', 'systemRoot', `${code}; return Panel;`)(
  useCallback, useEffect, useRef, () => system.home(), () => system.downloads(), localFolderHere, localRootOf, () => systemRoot('Win32'),
) as (props: Record<string, unknown>) => null;

const listing = await transformWithOxc(`${section('  const loadLocalFiles = useCallback(', '\n  const loadLocalFiles2')}
${settle}
${section('  const changeLocalDirectory = useLatestCallback(', '\n  const chooseEndpointLocalFolder =')}
${connect}`, 'local-folder-listing.ts');
/** App's own listing under its own connection, on a system that lists every folder. */
function loader(currentLocalPathRef: { current: string }, list: (path: string) => Promise<void>, homeDir: () => Promise<string>) {
  const nothing = () => {};
  const scope: Record<string, unknown> = {
    useLatestCallback: (call: unknown) => call, isSyncNavigation: false,
    setLocalListLoading: nothing, localNavGate: { enter: () => true, leave: nothing },
    currentLocalPathRef, homeDir, localFolderHere, localRootOf, systemRoot: () => systemRoot('Win32'), useCallback: (call: unknown) => call,
    loadLocalPendingRef: { current: null }, loadLocalCallIdRef: { current: 0 }, loadLocalNavigationRef: { current: 0 }, loadLocalWaitersRef: { current: new Set() },
    invoke: async (_: string, { path }: { path: string }) => { await list(path); return []; }, showHiddenFiles: false, rememberLastFolder: false,
    setLocalFiles: nothing, setCurrentLocalPath: nothing, setSelectedLocalFiles: nothing, setIsTrashView: nothing, updateAppSettings: nothing, addRecentPath: nothing,
    isGvfsMtpPath, needsRemovableMediaPlug: () => false, notify: { error: nothing, warning: nothing }, t: (key: string) => key,
    activityLog: { log: nothing }, humanLog: { logNavigate: nothing },
  };
  return new Function(...Object.keys(scope), `${listing.code}; return { load: loadLocalFiles, connect: safeChangeLocalDirectory, navigate: changeLocalDirectory };`)(...Object.values(scope)) as {
    navigate: (path: string) => Promise<string | null>; load: (path: string) => Promise<boolean>; connect: (path: string) => Promise<string>;
  };
}

const refresh = await transformWithOxc(`function Panels({ currentLocalPath, currentLocalPath2, loadLocalFiles, loadLocalFiles2, api }) {
  const flattenSearchParse = { active: false };
${section('  const refreshLocalPanelForPath =', '\n  const changeLocalDirectory2 =')}
  api.refresh ??= refreshLocalPanelForPath;
  return null;
}`, 'local-panel-refresh.ts');
/** The two local panels, whose `api.refresh` stays the one of the first render, as in a download. */
const Panels = new Function('useCallback', 'useLatestCallback', 'localPanelShows', `${refresh.code}; return Panels;`)(
  useCallback, useLatestCallback, (dir: string, panel: string) => dir === panel,
) as (props: Record<string, unknown>) => null;

let root: Root | null = null;
afterEach(async () => { await act(async () => root?.unmount()); root = null; Object.assign(system, answers); });

/** The folder the panel shows. */
const opened = { current: '' };
/** The listing still loading, and who waits for its end. */
const pending = { current: null as number | null };
const waiters = { current: new Set<() => void>() };

/** Starts App's panel on Windows, where only the folders in `existing` open. */
async function start(settings: Record<string, unknown>, existing: string[]) {
  const errors: string[] = [];
  const currentLocalPathRef = opened;
  opened.current = '';
  pending.current = null;
  const loadLocalCallIdRef = { current: 0 };
  const loadLocalNavigationRef = { current: 0 };
  const loadLocalFiles = vi.fn(async (path: string) => {
    if (!path) return false;
    loadLocalCallIdRef.current += 1;
    if (!/^[A-Za-z]:[\\/]|^[\\/]{2}/.test(path)) errors.push('Path must be absolute');
    else if (!existing.includes(path)) errors.push('Path does not exist');
    else { currentLocalPathRef.current = path; return true; }
    return false;
  });
  const api = {} as { show: () => Promise<void>; connect: (path: string) => Promise<string> };
  const updateAppSettings = vi.fn(async (change: (old: object) => object) => change({ theme: 'dark' }));
  const setIsTrashView = vi.fn();
  const notify = { warning: vi.fn(() => 'id'), error: vi.fn() };
  const props = {
    settings, loadLocalFiles, currentLocalPathRef, loadLocalPendingRef: pending, loadLocalWaitersRef: waiters, loadLocalCallIdRef, loadLocalNavigationRef, api, notify,
    updateAppSettings, setIsTrashView, rememberLastFolder: settings.rememberLastFolder === true,
    settingsRead: () => system.settings(), ready: vi.fn(), humanLog: { logNavigate: vi.fn() }, addRecentPath: vi.fn(), t: (key: string) => key,
  };
  (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
  root = createRoot(document.createElement('div'));
  const render = () => act(async () => root!.render(createElement(Panel, { ...props, currentLocalPath: currentLocalPathRef.current })));
  await render();
  await render();
  return { api, errors, notify, ready: props.ready, loadLocalFiles, loadLocalCallIdRef, loadLocalNavigationRef, setIsTrashView, updateAppSettings, folder: () => currentLocalPathRef.current };
}

describe('the local folder of a new tab on Windows', () => {
  it('opens the home folder for a server whose folder is of another system, and says so', async () => {
    const panel = await start({}, [HOME]);
    await expect(panel.api.connect('/home/me/site')).resolves.toBe(HOME);
    expect(panel.errors).toEqual([]);
    expect(panel.notify.warning).toHaveBeenCalledTimes(1);
  });

  it('opens the server folder when it is of this computer', async () => {
    const panel = await start({}, [HOME, 'D:\\Work']);
    await expect(panel.api.connect('D:\\Work')).resolves.toBe('D:\\Work');
    expect(panel.notify.warning).not.toHaveBeenCalled();
  });

  it('starts on the home folder when the remembered one is of another system', async () => {
    const panel = await start({ rememberLastFolder: true, lastLocalPath: '/home/me' }, [HOME]);
    expect(panel.folder()).toBe(HOME);
    expect(panel.errors).toEqual([]);
  });

  it('starts on the next folder when the saved ones are gone', async () => {
    const saved = { rememberLastFolder: true, lastLocalPath: 'E:\\usb', defaultLocalPath: 'D:\\Work' };
    expect((await start(saved, [HOME, 'D:\\Work'])).folder()).toBe('D:\\Work');
    await act(async () => root?.unmount());
    expect((await start(saved, [HOME])).folder()).toBe(HOME);
  });

  it('opens AeroFile on the home folder, never on "/", when the start-up opened none', async () => {
    const panel = await start({}, []);
    expect(panel.folder()).toBe('');
    panel.errors.length = 0;
    await panel.api.show();
    expect(panel.errors).toEqual(['Path does not exist']);
  });

  it('keeps the folder the user opened while the start-up reads the settings', async () => {
    const saved = { rememberLastFolder: true, lastLocalPath: 'E:\\usb', defaultLocalPath: 'D:\\Work' };
    system.settings = async () => { opened.current = 'F:\\Photos'; };
    const panel = await start(saved, [HOME, 'E:\\usb', 'D:\\Work']);
    expect(panel.folder()).toBe('F:\\Photos');
    expect(panel.loadLocalFiles).not.toHaveBeenCalled();
  });

  it('keeps the folder the user opened while the start-up asks for Downloads', async () => {
    system.downloads = async () => { opened.current = 'F:\\Photos'; return `${HOME}\\Downloads`; };
    expect((await start({}, [`${HOME}\\Downloads`])).folder()).toBe('F:\\Photos');
  });

  it.each([
    ['fails', '', HOME], ['opens', 'F:\\Photos', 'F:\\Photos'],
  ])('waits for a folder already opening, when it %s', async (_, shown, expected) => {
    system.settings = async () => { pending.current = 1; };
    const panel = await start({}, [HOME]);
    expect(panel.loadLocalFiles).not.toHaveBeenCalled();
    // The window shows meanwhile.
    expect(panel.ready).toHaveBeenCalled();
    await act(async () => {
      opened.current = shown;
      pending.current = null;
      const all = [...waiters.current];
      waiters.current.clear();
      all.forEach(settle => settle());
    });
    expect(panel.folder()).toBe(expected);
  });

  it('leaves the folder the user opened while the home folder is asked for', async () => {
    const panel = await start({ rememberLastFolder: true }, [HOME, 'D:\\Work']);
    panel.loadLocalFiles.mockClear();
    system.home = async () => { panel.loadLocalNavigationRef.current += 1; opened.current = 'F:\\Photos'; return HOME; };
    await expect(panel.api.connect('D:\\Work')).resolves.toBe('F:\\Photos');
    expect(panel.loadLocalFiles).not.toHaveBeenCalled();
    expect(panel.updateAppSettings).not.toHaveBeenCalled();
  });

  it.each([
    ['the folder of the server', 'D:\\Work', 'D:\\Work'], ['the home folder in its place', 'E:\\gone', HOME],
  ])('leaves Trash and remembers %s', async (_, asked, shown) => {
    const panel = await start({ rememberLastFolder: true }, [HOME, 'D:\\Work']);
    await expect(panel.api.connect(asked)).resolves.toBe(shown);
    expect(panel.setIsTrashView).toHaveBeenCalledExactlyOnceWith(false);
    expect(panel.updateAppSettings).toHaveBeenCalledOnce();
    await expect(panel.updateAppSettings.mock.results[0].value).resolves.toEqual({ theme: 'dark', lastLocalPath: shown });
  });

  it('remembers no folder when the setting is off', async () => {
    const panel = await start({}, [HOME]);
    await panel.api.connect(HOME);
    expect(panel.setIsTrashView).toHaveBeenCalledWith(false);
    expect(panel.updateAppSettings).not.toHaveBeenCalled();
  });

  it('starts on the share when the home folder and Downloads both moved', async () => {
    system.home = async () => '\\\\server\\homes\\me';
    system.downloads = async () => { throw new Error('no Downloads'); };
    const panel = await start({}, ['\\\\server\\homes']);
    expect(panel.folder()).toBe('\\\\server\\homes');
  });

  it('records no local folder when even the share never opened', async () => {
    system.home = async () => '\\\\server\\homes\\me';
    const panel = await start({ rememberLastFolder: true }, []);
    await expect(panel.api.connect('E:\\gone')).resolves.toBe('');
    expect(panel.updateAppSettings).not.toHaveBeenCalled();
  });

  it('skips the local refresh of a reconnect if no local folder ever opened', async () => {
    const source = section('      // Also refresh local files for this session', '      // A newer switch or connect');
    const { code } = await transformWithOxc(`async function refreshLocal() { ${source} }`, 'local-switch.ts');
    const invoke = vi.fn(async () => []);
    const scope = {
      invoke, showHiddenFiles: false, connectScope: { step: (f: () => unknown) => f(), assert: vi.fn() },
      setLocalFiles: vi.fn(), setCurrentLocalPath: vi.fn(), targetSession: { localPath: '' }, logger: { warn: vi.fn() },
    };
    const refreshLocal = new Function(...Object.keys(scope), `${code}; return refreshLocal;`)(...Object.values(scope));
    await refreshLocal();
    expect(invoke).not.toHaveBeenCalled();
    scope.targetSession.localPath = HOME;
    await refreshLocal();
    expect(invoke).toHaveBeenCalledExactlyOnceWith('get_local_files', { path: HOME, showHidden: false });
  });

  it.each(['connect', 'navigate'] as const)('records the folder actually opened when the phone was unplugged (%s)', async action => {
    const phone = '/run/user/1000/gvfs/mtp:host=phone/DCIM';
    const shown = { current: '/old' };
    const panel = loader(shown, async path => {
      if (path === phone) throw new Error('unplugged');
    }, async () => '/home/me');
    const recorded = await panel[action](phone);
    expect(shown.current).toBe('/home/me');
    expect(recorded).toBe(shown.current);
  });

  it('opens the share when a home folder on a server cannot be listed', async () => {
    system.home = async () => '\\\\server\\homes\\me';
    const panel = await start({}, ['\\\\server\\homes']);
    await expect(panel.api.connect('E:\\gone')).resolves.toBe('\\\\server\\homes');
    expect(panel.folder()).toBe('\\\\server\\homes');
  });

  it('leaves the folder the user opened while the one of the server was loading', async () => {
    const panel = await start({ rememberLastFolder: true }, [HOME, 'D:\\Work']);
    let answer = (_opened: boolean) => {};
    panel.loadLocalFiles.mockClear();
    panel.loadLocalFiles.mockImplementationOnce(() => { panel.loadLocalCallIdRef.current += 1; return new Promise(resolve => { answer = resolve; }); });
    const connecting = panel.api.connect('D:\\Work');
    await vi.waitFor(() => expect(panel.loadLocalFiles).toHaveBeenCalledOnce());
    // The user's folder answers first, and App discards the older answer.
    panel.loadLocalCallIdRef.current += 1;
    panel.loadLocalNavigationRef.current += 1;
    opened.current = 'F:\\Photos';
    answer(false);
    await expect(connecting).resolves.toBe('F:\\Photos');
    expect(panel.loadLocalFiles).toHaveBeenCalledOnce();
    expect(panel.notify.warning).not.toHaveBeenCalled();
    expect(panel.updateAppSettings).not.toHaveBeenCalled();
  });

  it.each([['while it asks for the home folder', true], ['while it loads the folder of the server', false]])('opens the folder of the server over a reload of the old one, %s', async (_, early) => {
    const shown = { current: 'F:\\Photos' };
    const asked: string[] = [];
    const reload = () => { void app.load(shown.current); };
    const app = loader(shown, async path => {
      asked.push(path);
      await Promise.resolve();
      if (!early && asked.length === 1) reload();
    }, async () => { if (early) reload(); return HOME; });
    await expect(app.connect('D:\\Work')).resolves.toBe('D:\\Work');
    expect(shown.current).toBe('D:\\Work');
    // Not so when it is another folder the user opened.
    shown.current = 'F:\\Photos';
    asked.length = 0;
    const user = loader(shown, async path => {
      asked.push(path);
      await Promise.resolve();
      if (!early && asked.length === 1) void user.load('G:\\Music');
    }, async () => { if (early) void user.load('G:\\Music'); return HOME; });
    await user.connect('D:\\Work');
    await vi.waitFor(() => expect(shown.current).toBe('G:\\Music'));
    expect(asked).toEqual(early ? ['G:\\Music'] : ['D:\\Work', 'G:\\Music']);
  });

  it.each([true, false])('keeps the first folder the user opens over a connection (waiting for home: %s)', async early => {
    const shown = { current: '' };
    const chosen = 'G:\\Photos';
    const server = 'D:\\Work';
    const panel = loader(shown, async path => {
      if (!early && path === server && !shown.current) {
        await Promise.resolve();
        await panel.navigate(chosen);
      }
    }, async () => {
      if (early) await panel.navigate(chosen);
      return HOME;
    });
    await expect(panel.connect(server)).resolves.toBe(chosen);
    expect(shown.current).toBe(chosen);
  });

  it.each([true, false])('keeps the folder already shown when the user opens it again over a connection (waiting for home: %s)', async early => {
    const shown = { current: 'F:\\Photos' };
    const server = 'D:\\Work';
    let again = false;
    const panel = loader(shown, async path => {
      if (!early && path === server && !again) {
        again = true;
        await Promise.resolve();
        await panel.navigate('F:\\Photos');
      }
    }, async () => {
      if (early) await panel.navigate('F:\\Photos');
      return HOME;
    });
    await expect(panel.connect(server)).resolves.toBe('F:\\Photos');
    expect(shown.current).toBe('F:\\Photos');
  });

  it('leaves the panels where the user went while a download ran', async () => {
    const [Old, New] = ['F:\\Old', 'F:\\New'];
    const [loadLocalFiles, loadLocalFiles2] = [vi.fn(async () => true), vi.fn(async () => true)];
    const api = {} as { refresh: (dir: string) => Promise<void> };
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    root = createRoot(document.createElement('div'));
    const show = (folder: string) => act(async () => root!.render(createElement(Panels, { currentLocalPath: folder, currentLocalPath2: folder, loadLocalFiles, loadLocalFiles2, api })));
    await show(Old);
    await show(New);
    await api.refresh(Old);
    expect(loadLocalFiles).not.toHaveBeenCalled();
    expect(loadLocalFiles2).not.toHaveBeenCalled();
    await api.refresh(New);
    expect(loadLocalFiles).toHaveBeenCalledExactlyOnceWith(New);
    expect(loadLocalFiles2).toHaveBeenCalledExactlyOnceWith(New);
    // The reloads after a sync and after a change made by the agent.
    expect(section('setRemoteSyncResult({ report, localLocal: true', '} catch')).not.toMatch(/\(currentLocalPath2?\)/);
    expect(section('onFileMutation={', 'onSaveFile=')).toContain('loadLocalFiles(currentLocalPathRef.current)');
  });

  it('reports the folder still shown when nothing opens', async () => {
    const panel = await start({}, [HOME]);
    panel.loadLocalFiles.mockResolvedValue(false);
    await expect(panel.api.connect('E:\\gone')).resolves.toBe(HOME);
    expect(panel.updateAppSettings).not.toHaveBeenCalled();
  });

  it('asks only for folders of this system when it names no home folder', async () => {
    system.home = async () => { throw new Error('no home'); };
    const panel = await start({ rememberLastFolder: true, lastLocalPath: '/home/me' }, []);
    await panel.api.show();
    await panel.api.connect('/home/me/site');
    expect(panel.loadLocalFiles.mock.calls.map(([path]) => path)).toContain('C:/');
    expect(panel.errors).not.toContain('Path must be absolute');
  });

  it('has no other place that opens "/" for a missing folder', () => {
    expect(app).not.toMatch(/loadLocalFiles\(currentLocalPath \|\| '\/'\)/);
    expect(app).not.toMatch(/changeLocalDirectory\((?:quickConnectDirs\.localDir|oauthLocalDir)\)/);
  });
});
