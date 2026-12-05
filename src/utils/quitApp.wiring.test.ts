// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import APP from '../App.tsx?raw';
import TITLEBAR from '../components/CustomTitlebar.tsx?raw';

/**
 * Wiring guard for the File > Quit fix: the custom titlebar's Quit must leave
 * through the `quit_app` backend command (the real exit path), never through
 * `getCurrentWindow().close()`, which CloseRequested turns into hide-to-tray
 * when close-to-tray or AeroCloud is on. The titlebar X button must keep
 * `close()` so close-to-tray still works there, and the Linux Ctrl+Q binding
 * must stay registered.
 */
describe('quit wiring guards', () => {
  it('onQuit in App.tsx goes through quitApp/quit_app and never closes the window', () => {
    const line = APP.split('\n').find((l) => l.includes('onQuit={'));
    expect(line, 'App.tsx passes an onQuit prop').toBeDefined();
    expect(line).toContain('quitApp(');
    expect(line).not.toContain('close()');
  });

  it('App.tsx registers the Ctrl+Q keydown handler through isQuitShortcut', () => {
    expect(APP).toContain('isQuitShortcut(e)');
    expect(APP).toContain("window.addEventListener('keydown', onKeyDown, true)");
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
