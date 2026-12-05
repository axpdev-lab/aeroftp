// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import APP from '../App.tsx?raw';
import TITLEBAR from '../components/CustomTitlebar.tsx?raw';

/**
 * Wiring guard for the File > Quit fix: the custom titlebar's Quit must leave
 * through the guarded quit handler (which ends in the `quit_app` backend
 * command, never `getCurrentWindow().close()`, which CloseRequested turns
 * into hide-to-tray when close-to-tray or AeroCloud is on). The titlebar X
 * button must keep `close()` so close-to-tray still works there, and the
 * Ctrl+Q useEffect must register and remove the same keydown handler.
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
