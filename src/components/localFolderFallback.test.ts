// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement, useCallback, useEffect, useRef } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { transformWithOxc } from 'vite';
import { afterEach, describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import { localFolderHere, localRootOf } from '../utils/localStartFolder';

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
const connect = section('  const safeChangeLocalDirectory =', '\n  // Handle sync nav dialog actions');

const { code } = await transformWithOxc(`function Panel(props) {
  const { settings, loadLocalFiles, currentLocalPath, currentLocalPathRef, loadLocalPendingRef, api } = props;
  const localFilesInitStarted = useRef(false);
  const localFilesInitDone = useRef(false);
  const SETTINGS_KEY = 'settings';
  const secureGetWithFallback = async () => settings;
  const setLocalFilesBootstrapped = () => {};
  const signalAppReady = props.ready;
  const { humanLog, addRecentPath, notify, t } = props;
${startUp}
${show}
${connect}
  api.show = showLocalFolder;
  api.connect = safeChangeLocalDirectory;
  return null;
}`, 'local-folder-fallback.ts');

const HOME = 'C:\\Users\\me';
const Panel = new Function('useCallback', 'useEffect', 'useRef', 'homeDir', 'downloadDir', 'localFolderHere', 'localRootOf', `${code}; return Panel;`)(
  useCallback, useEffect, useRef, async () => HOME, async () => `${HOME}\\Downloads`, localFolderHere, localRootOf,
) as (props: Record<string, unknown>) => null;

let root: Root | null = null;
afterEach(async () => { await act(async () => root?.unmount()); root = null; });

/** Starts App's panel on Windows, where only the folders in `existing` open. */
async function start(settings: Record<string, unknown>, existing: string[]) {
  const errors: string[] = [];
  const currentLocalPathRef = { current: '' };
  const loadLocalFiles = vi.fn(async (path: string) => {
    if (!path) return false;
    if (!/^[A-Za-z]:[\\/]|^[\\/]{2}/.test(path)) errors.push('Path must be absolute');
    else if (!existing.includes(path)) errors.push('Path does not exist');
    else { currentLocalPathRef.current = path; return true; }
    return false;
  });
  const api = {} as { show: () => Promise<void>; connect: (path: string) => Promise<string> };
  const notify = { warning: vi.fn(() => 'id'), error: vi.fn() };
  const props = {
    settings, loadLocalFiles, currentLocalPathRef, loadLocalPendingRef: { current: null }, api, notify,
    ready: vi.fn(), humanLog: { logNavigate: vi.fn() }, addRecentPath: vi.fn(), t: (key: string) => key,
  };
  (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
  root = createRoot(document.createElement('div'));
  const render = () => act(async () => root!.render(createElement(Panel, { ...props, currentLocalPath: currentLocalPathRef.current })));
  await render();
  await render();
  return { api, errors, notify, folder: () => currentLocalPathRef.current };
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

  it('has no other place that opens "/" for a missing folder', () => {
    expect(app).not.toMatch(/loadLocalFiles\(currentLocalPath \|\| '\/'\)/);
    expect(app).not.toMatch(/changeLocalDirectory\((?:quickConnectDirs\.localDir|oauthLocalDir)\)/);
  });
});
