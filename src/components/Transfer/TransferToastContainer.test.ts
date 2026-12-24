// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTransferEvents } from '../../hooks/useTransferEvents';
import { TransferToastContainer } from './TransferToastContainer';

const listeners = vi.hoisted(() => new Map<string, (event: { payload: unknown }) => void>());
vi.mock('@tauri-apps/api/event', () => ({
    listen: (name: string, handler: (event: { payload: unknown }) => void) => {
        listeners.set(name, handler);
        return Promise.resolve(() => undefined);
    },
}));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../../hooks/useTheme', () => ({
    useTheme: () => ({ theme: 'light', isDark: false }),
    getEffectiveTheme: () => 'light',
}));

type Options = Parameters<typeof useTransferEvents>[0];

let root: Root;
let host: HTMLDivElement;

/** The real hook feeding the real card container, as in App. */
const mount = async () => {
    const options = {
        t: (key: string) => key,
        activityLog: { updateEntry: () => undefined },
        humanLog: { logStart: () => 'log', logRaw: () => 'log' },
        transferQueue: { items: [], markAsFolder: vi.fn(), startTransfer: vi.fn(), setProgress: vi.fn(), addItem: vi.fn(() => 'q1') },
        notify: { success: () => null, error: () => null, errorToastOnly: () => null, info: () => null, warning: () => null },
        setActiveTransfer: () => undefined,
        loadRemoteFiles: () => undefined,
        loadLocalFiles: () => undefined,
        currentLocalPath: '/home/u/work',
        currentRemotePath: '/srv/data',
    } as unknown as Options;
    const App = () => {
        useTransferEvents(options);
        return createElement(TransferToastContainer);
    };
    await act(async () => root.render(createElement(App)));
};

const emit = async (payload: Record<string, unknown>) => {
    await act(async () => listeners.get('transfer_event')!({ payload }));
};
const wait = async (ms: number) => {
    await act(async () => { vi.advanceTimersByTime(ms); });
};
const cardShows = (name: string) => host.textContent?.includes(name) ?? false;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.useFakeTimers();
    listeners.clear();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    vi.useRealTimers();
});

// CodeRabbit on #1752: a copy the provider does not count sends only its
// start and its terminal event, and the card's 30 s "no progress" timeout
// closed it while the copy still ran.
describe('the floating card of a server copy', () => {
    const copy = { transfer_id: 'server-copy-1', filename: 'archive', direction: 'server-copy', path: '/bucket/archive' };

    it('stays open from the start to the terminal event of a silent copy', async () => {
        await mount();
        await emit({ ...copy, event_type: 'start', message: '/bucket/archive -> /backup/archive' });
        expect(cardShows('archive')).toBe(true);
        await wait(5 * 60_000);
        expect(cardShows('archive')).toBe(true);
        await emit({ ...copy, event_type: 'complete', message: 'Copied server-side' });
        expect(cardShows('archive')).toBe(false);
    });

    it('still closes the card of a download that sends nothing for 30 s', async () => {
        await mount();
        await emit({ event_type: 'start', transfer_id: 'dl-1', filename: 'stuck.iso', direction: 'download', path: '/home/u/work/stuck.iso' });
        expect(cardShows('stuck.iso')).toBe(true);
        await wait(40_000);
        expect(cardShows('stuck.iso')).toBe(false);
    });
});
