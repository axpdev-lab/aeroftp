// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { transformWithOxc } from 'vite';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import APP from '../App.tsx?raw';
import PANEL from './IntroHub/MyServersPanel.tsx?raw';
import { connectWaitFor, connectWaitOf, duringConnectWait } from '../utils/connectWait';
import { countedOAuthLogin } from '../utils/oauthLogins';

vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
import { StillConnectingReason } from './StillConnectingReason';

const deferred = () => {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
};

describe('the text of the "Still connecting" dialog', () => {
  let host: HTMLDivElement;
  let root: Root;
  let live: string | null;
  const shown = () => Array.from(host.querySelectorAll('p')).map(p => p.textContent);

  beforeEach(() => {
    (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    root = createRoot(host);
    live = 'token-1';
    act(() => root.render(<StillConnectingReason connectToken={() => live} />));
  });
  afterEach(() => act(() => root.unmount()));

  it('says the browser is waiting while a sign-in of this attempt runs, and only then', async () => {
    expect(shown()).toEqual(['toast.stillConnectingHint']);
    const login = deferred();
    let done!: Promise<void>;
    await act(async () => { done = countedOAuthLogin('dropbox:p1', () => login.promise, 'token-1'); });
    expect(shown()).toEqual(['toast.stillConnectingBrowser']);
    await act(async () => { login.resolve(); await done; });
    expect(shown()).toEqual(['toast.stillConnectingHint']);
  });

  it('goes back to the general text when the sign-in fails', async () => {
    const login = deferred();
    let done!: Promise<unknown>;
    await act(async () => { done = countedOAuthLogin('box:p1', () => login.promise, 'token-1').catch(error => error); });
    expect(shown()).toEqual(['toast.stillConnectingBrowser']);
    await act(async () => { login.reject('denied'); expect(await done).toBe('denied'); });
    expect(shown()).toEqual(['toast.stillConnectingHint']);
  });

  it('adds the inbox to the general text for pCloud WebDAV', async () => {
    const login = deferred();
    let done!: Promise<void>;
    await act(async () => { done = duringConnectWait('token-1', 'email', () => login.promise); });
    expect(shown()).toEqual(['toast.stillConnectingHint', 'toast.stillConnectingEmail']);
    await act(async () => { login.resolve(); await done; });
  });

  it('never shows the wait of another attempt', async () => {
    const older = deferred();
    let done!: Promise<void[]>;
    await act(async () => {
      done = Promise.all([
        duringConnectWait('token-0', 'email', () => older.promise),
        // A sign-in outside a connect attempt (the AeroCloud setup).
        countedOAuthLogin('dropbox:p2', () => older.promise),
      ]);
    });
    expect(shown()).toEqual(['toast.stillConnectingHint']);
    await act(async () => { older.resolve(); await done; });
  });
});

describe('the connects that tell what they wait for', () => {
  it('a connect with the password holds the wait of its server until it ends', async () => {
    const from = APP.indexOf('  const runConnect = useCallback(');
    const source = APP.slice(from, APP.indexOf('  }), [cancellableConnect, showConnectWarnings]);', from));
    const { code } = await transformWithOxc(`${source}  }));\nreturn runConnect;`, 'run-connect.ts');
    const seen: unknown[] = [];
    const given: Record<string, unknown> = {
      useCallback: <F,>(f: F) => f,
      cancellableConnect: (run: (token: string) => Promise<unknown>) => run('token-7'),
      wentOnOverScpRef: { current: false }, connectWaitOf, duringConnectWait,
      noteSavedAccountStamp: () => {}, showConnectWarnings: () => {},
      invoke: async () => { seen.push(connectWaitFor('token-7')); return {}; },
    };
    const runConnect = new Function(...Object.keys(given), code)(...Object.values(given)) as
      (command: string, params: Record<string, unknown>) => Promise<unknown>;
    await runConnect('provider_connect', { protocol: 'webdav', server: 'https://ewebdav.pcloud.com' });
    await runConnect('provider_connect', { protocol: 'webdav', server: 'https://dav.example.org' });
    expect(seen).toEqual(['email', null]);
    expect(connectWaitFor('token-7')).toBeNull();
  });

  it('an attempt that replaces another one closes its dialog', async () => {
    const from = APP.indexOf('  const beginConnectAttempt = useCallback(');
    const source = APP.slice(from, APP.indexOf('  }, []);', from));
    const { code } = await transformWithOxc(`${source}  }, []);\nreturn beginConnectAttempt;`, 'begin.ts');
    let open = false;
    let tokens = 0;
    const given: Record<string, unknown> = {
      useCallback: <F,>(f: F) => f, makeConnectToken: () => `token-${++tokens}`,
      activeConnectTokenRef: { current: null }, connectCancelledRef: { current: false },
      stillConnectingTimerRef: { current: null }, STILL_CONNECTING_DELAY_MS: 8000,
      setStillConnecting: (value: boolean) => { open = value; },
    };
    vi.useFakeTimers();
    try {
      const begin = new Function(...Object.keys(given), code)(...Object.values(given)) as () => string;
      begin();
      vi.advanceTimersByTime(8000);
      expect(open).toBe(true);
      begin();
      expect(open).toBe(false);
      vi.advanceTimersByTime(8000);
      expect(open).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it('every browser sign-in inside a connect attempt names its attempt', () => {
    const logins = (source: string) => source.match(/countedOAuthLogin\([^\n]+_full_auth'[^\n]+/g) ?? [];
    const panel = logins(PANEL);
    expect(panel).toHaveLength(4);
    for (const line of panel) expect(line).toMatch(/_full_auth', \{ params \}\), connectToken\)/);
    const attempts = logins(APP).filter(line => line.includes('connect_token'));
    expect(attempts).toHaveLength(1);
    expect(attempts[0]).toContain('connect_token: token } }), token)');
  });
});
