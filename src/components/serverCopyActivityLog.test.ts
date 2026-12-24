// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ActivityLogProvider, useActivityLog, type ActivityLogContextValue } from '../hooks/useActivityLog';
import { useTransferEvents } from '../hooks/useTransferEvents';
import { INBOX, REMOTE, fixture, remote } from './appTransfers.testkit';

const listeners = vi.hoisted(() => new Map<string, (event: { payload: unknown }) => void>());
vi.mock('@tauri-apps/api/event', () => ({
    listen: (name: string, handler: (event: { payload: unknown }) => void) => {
        listeners.set(name, handler);
        return Promise.resolve(() => undefined);
    },
}));

type Options = Parameters<typeof useTransferEvents>[0];
type Fixture = ReturnType<typeof fixture>;

let root: Root;
let host: HTMLDivElement;

/** App's paste and App's transfer-event hook over one Activity Log. */
const mountEvents = async (f: Fixture) => {
    const options = {
        t: f.t,
        activityLog: { updateEntry: f.humanLog.updateEntry },
        humanLog: f.humanLog,
        transferQueue: { ...f.transferQueue, items: [] },
        notify: f.notify,
        setActiveTransfer: () => undefined,
        loadRemoteFiles: () => undefined,
        loadLocalFiles: () => undefined,
        currentLocalPath: '/home/me',
        currentRemotePath: REMOTE,
    } as unknown as Options;
    const Probe = () => {
        useTransferEvents(options);
        return null;
    };
    await act(async () => root.render(createElement(Probe)));
};

/** The backend's `provider_server_copy`: the events it sends, then its answer. */
const backendCopy = (f: Fixture, events: (id: string, from: string, to: string) => Record<string, unknown>[], answer: () => unknown) => {
    const original = f.invoke.getMockImplementation()!;
    f.invoke.mockImplementation((async (command: string, args?: Record<string, any>) => {
        if (command !== 'provider_server_copy') return original(command, args);
        const send = listeners.get('transfer_event')!;
        for (const payload of events(args!.transferId, args!.from, args!.to)) send({ payload });
        return answer();
    }) as typeof original);
};
const lifecycle = (terminal: string, message: string) => (id: string, from: string, to: string) => {
    const copy = { transfer_id: id, filename: 'a.txt', direction: 'server-copy', path: from };
    return [
        { ...copy, event_type: 'start', message: `${from} -> ${to}` },
        { ...copy, event_type: terminal, message },
    ];
};
/** Copy then paste one file; the Activity Log entries the paste wrote. */
const paste = async (f: Fixture) => {
    f.clipboardCopy([{ name: 'a.txt', path: `${REMOTE}/a.txt`, is_dir: false }], true, REMOTE);
    const before = f.activityLogEntries.length;
    await f.clipboardPaste(true, INBOX);
    return f.activityLogEntries.slice(before);
};

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    listeners.clear();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

// CodeRabbit on #1752: the copy's own events open and close its Activity Log
// entry, and the paste wrote a second terminal line for the same copy
// (a stopped copy left an error line and a success-status warning line).
describe('one Activity Log entry for each server copy', () => {
    it('closes the copy\'s own entry when it is stopped, and only toasts', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] } });
        await mountEvents(f);
        const stopped = 'Copy of /remote/a.txt stopped after 2 of 5 objects';
        backendCopy(f, lifecycle('cancelled', stopped), () => { throw new Error(stopped); });
        expect(await paste(f)).toEqual([expect.objectContaining({ status: 'cancelled', message: stopped })]);
        expect(f.notify.warningToastOnly).toHaveBeenCalledWith('toast.copyStopped', expect.stringContaining('stopped after 2 of 5 objects'));
        expect(f.notify.warning).not.toHaveBeenCalled();
    });

    it('closes the copy\'s own entry when it fails, and only toasts', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] } });
        await mountEvents(f);
        const failed = 'Failed to copy: permission denied';
        backendCopy(f, lifecycle('error', failed), () => { throw new Error(failed); });
        expect(await paste(f)).toEqual([expect.objectContaining({ status: 'error', message: `${REMOTE}/a.txt -> ${INBOX}/a.txt: ${failed}` })]);
        expect(f.notify.errorToastOnly).toHaveBeenCalledWith('toast.copyFailed', expect.stringContaining('permission denied'));
        expect(f.notify.error).not.toHaveBeenCalled();
    });

    it('closes the copy\'s own entry when it completes, and only toasts the summary', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] } });
        await mountEvents(f);
        backendCopy(f, lifecycle('complete', 'Copied server-side'), () => undefined);
        expect(await paste(f)).toEqual([expect.objectContaining({ status: 'success', message: `${REMOTE}/a.txt -> ${INBOX}/a.txt: Copied server-side` })]);
        expect(f.notify.infoToastOnly).toHaveBeenCalledWith('toast.copyCompleted', 'a.txt');
        expect(f.notify.info).not.toHaveBeenCalled();
    });

    // CodeRabbit on #1752: nothing orders the command's answer after its
    // events, so a start can arrive once the paste has reported the end.
    it.each([
        ['stopped', 'cancelled', 'Copy of /remote/a.txt stopped after 2 of 5 objects', 'cancelled'],
        ['failed', 'error', 'Failed to copy: permission denied', 'error'],
        ['completed', 'complete', 'Copied server-side', 'success'],
    ])('writes one entry for a %s copy whose events arrive after its answer', async (_, terminal, message, status) => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] } });
        await mountEvents(f);
        let late: Record<string, unknown>[] = [];
        const events = lifecycle(terminal, message);
        backendCopy(f, (id, from, to) => { late = events(id, from, to); return []; }, () => {
            if (terminal !== 'complete') throw new Error(message);
        });
        const entries = await paste(f);
        expect(entries).toEqual([expect.objectContaining({ status, message: expect.stringContaining('a.txt') })]);
        const before = structuredClone(f.activityLogEntries);
        await act(async () => { for (const payload of late) listeners.get('transfer_event')!({ payload }); });
        expect(late).toHaveLength(2);
        expect(f.activityLogEntries).toEqual(before);
    });

    // The summary of the paste is skipped when any file fails, so it cannot be
    // the only record of a copy that completed before the failure.
    it('keeps the entry of a completed copy when the next file fails', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt'), remote('b.txt')] } });
        await mountEvents(f);
        const late: Record<string, unknown>[] = [];
        let copies = 0;
        backendCopy(f, (id, from, to) => {
            copies += 1;
            const failed = copies === 2;
            late.push(...lifecycle(failed ? 'error' : 'complete', failed ? 'Failed to copy: denied' : 'Copied server-side')(id, from, to));
            return [];
        }, () => { if (copies === 2) throw new Error('Failed to copy: denied'); });
        f.clipboardCopy(['a.txt', 'b.txt'].map(name => ({ name, path: `${REMOTE}/${name}`, is_dir: false })), true, REMOTE);
        const before = f.activityLogEntries.length;
        await f.clipboardPaste(true, INBOX);
        await act(async () => { for (const payload of late) listeners.get('transfer_event')!({ payload }); });
        expect(late).toHaveLength(4);
        expect(f.activityLogEntries.slice(before)).toEqual([
            expect.objectContaining({ status: 'success', message: expect.stringContaining(`${REMOTE}/a.txt -> `) }),
            expect.objectContaining({ status: 'error', message: expect.stringContaining('b.txt: ') }),
        ]);
    });

    it('logs a copy refused before its start, which has no entry of its own', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] } });
        await mountEvents(f);
        backendCopy(f, () => [], () => { throw new Error('Not connected to any provider'); });
        expect(await paste(f)).toEqual([expect.objectContaining({ status: 'error', message: expect.stringContaining('Not connected to any provider') })]);
        expect(f.notify.errorToastOnly).toHaveBeenCalledWith('toast.copyFailed', expect.stringContaining('Not connected to any provider'));
    });

    it('logs a failed copy inside an AeroVault, which sends no copy events', async () => {
        const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, vaultOverlay: true });
        await mountEvents(f);
        const original = f.invoke.getMockImplementation()!;
        f.invoke.mockImplementation((async (command: string, args?: Record<string, any>) => {
            if (command === 'aerovault_overlay_copy_entry') throw new Error('Vault entry is locked');
            return original(command, args);
        }) as typeof original);
        expect(await paste(f)).toEqual([expect.objectContaining({ status: 'error', message: expect.stringContaining('Vault entry is locked') })]);
        expect(f.notify.errorToastOnly).toHaveBeenCalledWith('toast.copyFailed', expect.stringContaining('Vault entry is locked'));
    });
});

// Greptile on #1752: the paste leaves the outcome to the copy's own entry, so
// a copy whose entry was cleared or evicted while it ran left no outcome.
it.each(['cleared', 'evicted'])('writes the outcome anew when the running entry was %s', async (how) => {
    let log!: ActivityLogContextValue;
    const Probe = () => {
        log = useActivityLog();
        return null;
    };
    await act(async () => root.render(createElement(ActivityLogProvider, null, createElement(Probe))));
    let id = '';
    await act(async () => { id = log.log('INFO', 'copying', 'running'); });
    await act(async () => {
        if (how === 'cleared') log.clear();
        else for (let i = 0; i < 500; i += 1) log.log('INFO', `other ${i}`);
    });
    // Progress does not bring back a row the user cleared; the end does.
    await act(async () => log.updateEntry(id, { message: 'copying 1/2' }));
    expect(log.entries.some(entry => entry.id === id)).toBe(false);
    await act(async () => log.updateEntry(id, { status: 'error', message: 'failed' }, 'INFO'));
    expect(log.entries.filter(entry => entry.id === id)).toEqual([expect.objectContaining({ operation: 'INFO', status: 'error', message: 'failed' })]);
    expect(log.entries.length).toBeLessThanOrEqual(500);
    await act(async () => log.updateEntry(id, { message: 'once' }, 'INFO'));
    expect(log.entries.filter(entry => entry.id === id)).toHaveLength(1);
});
