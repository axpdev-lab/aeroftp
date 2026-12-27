// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { dnsLogHostname } from './connectLogHost';

/** What a connect attempt waits for from the user: a sign-in to finish in the
 *  browser, or a message to approve in the inbox. */
export type ConnectWait = 'browser' | 'email';

/**
 * The wait of a connect with the password: pCloud WebDAV can hold the first
 * login from a new device until its email "New login attempt. Is this you?" is
 * approved (Ehud on #347).
 */
export function connectWaitOf(params: Record<string, unknown>): ConnectWait | null {
  if (params.protocol !== 'webdav' || typeof params.server !== 'string') return null;
  const host = dnsLogHostname(params.server)?.toLowerCase().replace(/\.$/, '');
  return host === 'webdav.pcloud.com' || host === 'ewebdav.pcloud.com' ? 'email' : null;
}

// By connect token, so an attempt never shows the wait of another one.
const waits = new Map<string, ConnectWait>();
const listeners = new Set<() => void>();
const changed = () => listeners.forEach(listener => listener());

/** What the attempt with `token` waits for from the user now, if anything. */
export function connectWaitFor(token: string | null | undefined): ConnectWait | null {
  return (token && waits.get(token)) || null;
}

export function subscribeConnectWaits(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

/** Runs `run`, a step of the attempt with `token` that can wait for the user. */
export async function duringConnectWait<T>(
  token: string | undefined,
  wait: ConnectWait | null,
  run: () => Promise<T>,
): Promise<T> {
  if (!token || !wait) return run();
  waits.set(token, wait);
  changed();
  try {
    return await run();
  } finally {
    waits.delete(token);
    changed();
  }
}
