// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTransferEvents } from './useTransferEvents';
import en from '../i18n/locales/en.json';

const listeners = vi.hoisted(() => new Map<string, (event: { payload: unknown }) => void>());
vi.mock('@tauri-apps/api/event', () => ({
    listen: (name: string, handler: (event: { payload: unknown }) => void) => {
        listeners.set(name, handler);
        return Promise.resolve(() => undefined);
    },
}));
vi.mock('../components/Transfer/TransferToastContainer', () => ({
    dispatchTransferToast: () => undefined,
}));

type Options = Parameters<typeof useTransferEvents>[0];

interface LogRow { id: string; operation: string; status: string; message: string }

/** In-memory Activity Log + humanLog sharing one entry list. */
const makeLog = () => {
    const entries: LogRow[] = [];
    let n = 0;
    const log = (operation: string, message: string, status = 'running'): string => {
        const id = `log_${++n}`;
        entries.push({ id, operation, status, message });
        return id;
    };
    const updateEntry = (id: string, updates: Partial<Pick<LogRow, 'status' | 'message'>>) => {
        const e = entries.find(x => x.id === id);
        if (e) Object.assign(e, updates);
    };
    const t = (key: string, params?: Record<string, string | number>) =>
        params ? `${key} ${Object.values(params).join(' ')}` : key;
    const activityLog = { updateEntry } as unknown as Options['activityLog'];
    const humanLog = {
        logStart: (op: string, params?: Record<string, string>) => log(op, `${op} ${params?.filename ?? ''}`, 'running'),
        logRaw: (key: string, type: string, params?: Record<string, unknown>, status?: 'running' | 'success' | 'error') =>
            log(type, `${key} ${Object.values(params ?? {}).join(' ')}`, status ?? 'running'),
        logError: (op: string, params?: Record<string, unknown>, existingId?: string) => {
            const message = `${op}_error ${Object.values(params ?? {}).join(' ')}`;
            if (existingId) { updateEntry(existingId, { status: 'error', message }); return existingId; }
            return log('ERROR', message, 'error');
        },
        updateEntry,
    } as unknown as Options['humanLog'];
    return { entries, activityLog, humanLog, t };
};

let root: Root;
let host: HTMLDivElement;

const mount = async (currentRemotePath: string, currentLocalPath: string, extra?: Record<string, unknown>) => {
    const { entries, activityLog, humanLog, t } = makeLog();
    const transferQueue = {
        items: [],
        markAsFolder: vi.fn(),
        startTransfer: vi.fn(),
        setProgress: vi.fn(),
        failTransfer: vi.fn(),
        completeTransfer: vi.fn(),
        cancelTransfer: vi.fn(),
        getItemNow: vi.fn(),
        addItem: vi.fn(() => 'q1'),
    };
    const toastErrorOnly = vi.fn();
    const notifyError = vi.fn(() => null);
    const notifyErrorToastOnly = vi.fn(() => null);
    const options = {
        t,
        activityLog,
        humanLog,
        transferQueue,
        notify: { success: () => null, error: notifyError, errorToastOnly: notifyErrorToastOnly, info: () => null, warning: () => null },
        toastErrorOnly,
        setActiveTransfer: () => undefined,
        loadRemoteFiles: () => undefined,
        loadLocalFiles: () => undefined,
        currentLocalPath,
        currentRemotePath,
        ...extra,
    } as unknown as Options;
    let controls!: ReturnType<typeof useTransferEvents>;
    const Probe = () => {
        controls = useTransferEvents(options);
        return null;
    };
    await act(async () => root.render(createElement(Probe)));
    return { entries, controls, toastErrorOnly, transferQueue, notifyError, notifyErrorToastOnly };
};

const emit = async (payload: Record<string, unknown>) => {
    await act(async () => listeners.get('transfer_event')!({ payload }));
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

describe('one failure line per failed transfer, with the real path', () => {
    it('resumed upload targeted at /Test-Quota while the panel shows /: one error entry naming the real target', async () => {
        const { entries, controls, toastErrorOnly } = await mount('/', '/home/u');
        // The caller (journal descriptor on resume) opened the entry and knows
        // the real target, which is NOT under the current folder.
        const logId = 'log_resume_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD x.bin' });
        controls.pendingFileLogIds.current.set('x.bin', [logId]);
        controls.pendingFileTargetPaths.current.set('x.bin', ['/Test-Quota/x.bin']);

        await emit({ event_type: 'start', transfer_id: 't-resume', filename: 'x.bin', direction: 'upload' });
        await emit({ event_type: 'error', transfer_id: 't-resume', filename: 'x.bin', direction: 'upload', message: 'Storage quota exceeded' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].id).toBe(logId); // updated in place, no second line
        expect(errorEntries[0].message).toContain('/Test-Quota/x.bin');
        expect(errorEntries[0].message).not.toContain(' /x.bin');
        // R1: the single line also carries the reason
        expect(errorEntries[0].message).toContain('Storage quota exceeded');
        expect(toastErrorOnly).toHaveBeenCalledTimes(1);
        expect(toastErrorOnly.mock.calls[0][1]).toContain('Storage quota exceeded');
    });

    it('direct upload failure: exactly one error entry, real remote path, error level', async () => {
        const { entries, controls, toastErrorOnly } = await mount('/', '/home/u');
        const logId = 'log_direct_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD quota-test-110mib.bin' });
        controls.pendingFileLogIds.current.set('quota-test-110mib.bin', [logId]);
        controls.pendingFileTargetPaths.current.set('quota-test-110mib.bin', ['/quota-test-110mib.bin']);

        await emit({ event_type: 'start', transfer_id: 't-direct', filename: 'quota-test-110mib.bin', direction: 'upload' });
        await emit({ event_type: 'error', transfer_id: 't-direct', filename: 'quota-test-110mib.bin', direction: 'upload', message: 'Storage quota exceeded' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/quota-test-110mib.bin');
        expect(errorEntries[0].message).toContain('Storage quota exceeded');
        expect(toastErrorOnly).toHaveBeenCalledTimes(1);
    });

    it('download failure names the real local target, one error entry', async () => {
        const { entries, controls } = await mount('/srv/data', '/home/u');
        const logId = 'log_dl_1';
        entries.push({ id: logId, operation: 'DOWNLOAD', status: 'running', message: 'DOWNLOAD x.bin' });
        controls.pendingFileLogIds.current.set('x.bin', [logId]);
        controls.pendingFileTargetPaths.current.set('x.bin', ['/home/u/Downloads/x.bin']);

        await emit({ event_type: 'start', transfer_id: 't-dl', filename: 'x.bin', direction: 'download' });
        await emit({ event_type: 'error', transfer_id: 't-dl', filename: 'x.bin', direction: 'download', message: 'read failed' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('activity.download_error_reason');
        expect(errorEntries[0].message).toContain('/home/u/Downloads/x.bin');
        expect(errorEntries[0].message).toContain('read failed');
    });

    it('start event with an explicit path keeps that path on the error line', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        const logId = 'log_path_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD y.bin' });
        controls.pendingFileLogIds.current.set('y.bin', [logId]);

        await emit({ event_type: 'start', transfer_id: 't-path', filename: 'y.bin', direction: 'upload', path: '/Elsewhere/y.bin' });
        await emit({ event_type: 'error', transfer_id: 't-path', filename: 'y.bin', direction: 'upload', message: 'boom' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/Elsewhere/y.bin');
    });
});

describe('pre-review #1643: error without start, read-only marker, late-start race', () => {
    it('(a) file_error consumes pendingFileTargetPaths and carries the reason in one entry', async () => {
        const { entries, controls, toastErrorOnly } = await mount('/', '/home/u');
        const logId = 'log_fe_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD x.bin' });
        controls.pendingFileLogIds.current.set('x.bin', [logId]);
        controls.pendingFileTargetPaths.current.set('x.bin', ['/Test-Quota/x.bin']);

        await emit({ event_type: 'file_start', transfer_id: 't-fe', filename: 'x.bin', path: '/shown/x.bin', direction: 'upload' });
        await emit({ event_type: 'file_error', transfer_id: 't-fe', filename: 'x.bin', path: '/shown/x.bin', direction: 'upload', message: 'Storage quota exceeded' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('activity.upload_error_reason');
        expect(errorEntries[0].message).toContain('Storage quota exceeded');
        // The failure entry reports the caller's target, not the event path.
        expect(errorEntries[0].message).toContain('/Test-Quota/x.bin');
        expect(errorEntries[0].message).not.toContain('/shown/x.bin');
        // The pending target was consumed, not leaked.
        expect(controls.pendingFileTargetPaths.current.get('x.bin')).toBeUndefined();
        expect(toastErrorOnly).not.toHaveBeenCalled(); // file_error has no toast branch
    });

    it('(b1) error without start adopts the caller-opened pending entry, with reason, one line', async () => {
        const { entries, controls, toastErrorOnly, notifyError } = await mount('/', '/home/u');
        const logId = 'log_nostart_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD x.bin' });
        controls.pendingFileLogIds.current.set('x.bin', [logId]);
        controls.pendingFileTargetPaths.current.set('x.bin', ['/Test-Quota/x.bin']);

        // No `start` first: the invoke rejected before the backend emitted it.
        await emit({ event_type: 'error', transfer_id: 't-nostart', filename: 'x.bin', direction: 'upload', message: 'Storage quota exceeded' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].id).toBe(logId); // the caller's line, updated in place
        expect(errorEntries[0].message).toContain('activity.upload_error_reason');
        expect(errorEntries[0].message).toContain('/Test-Quota/x.bin');
        expect(errorEntries[0].message).toContain('Storage quota exceeded');
        expect(controls.pendingFileLogIds.current.get('x.bin')).toBeUndefined();
        expect(controls.pendingFileTargetPaths.current.get('x.bin')).toBeUndefined();
        expect(toastErrorOnly).toHaveBeenCalledTimes(1);
        expect(notifyError).not.toHaveBeenCalled(); // no second INFO-typed log line
    });

    it('(b2) error without start and without pending entry writes one reasoned line with the real target', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        controls.pendingFileTargetPaths.current.set('x.bin', ['/Test-Quota/x.bin']);

        await emit({ event_type: 'error', transfer_id: 't-nostart2', filename: 'x.bin', direction: 'download', message: 'read failed' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('activity.download_error_reason');
        expect(errorEntries[0].message).toContain('/Test-Quota/x.bin');
        expect(errorEntries[0].message).toContain('read failed');
        expect(errorEntries[0].message).not.toContain('/home/u/x.bin'); // not the current-folder guess
        expect(controls.pendingFileTargetPaths.current.get('x.bin')).toBeUndefined();
    });

    it('(c) READ_ONLY_ERROR_PREFIX: one log line, localized toast, never notify.error', async () => {
        const { entries, toastErrorOnly, notifyError } = await mount('/', '/home/u');
        await emit({ event_type: 'start', transfer_id: 't-ro', filename: 'x.bin', direction: 'upload' });
        await emit({ event_type: 'error', transfer_id: 't-ro', filename: 'x.bin', direction: 'upload', message: 'Upload failed: Read-only endpoint: drive' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1); // notify.error would have added a second one
        expect(toastErrorOnly).toHaveBeenCalledTimes(1);
        expect(toastErrorOnly.mock.calls[0][0]).toBe('aeroShare.toast.readOnlyTitle');
        expect(notifyError).not.toHaveBeenCalled();
    });

    it('(c2) caller without the toastErrorOnly option falls back to notify.errorToastOnly', async () => {
        const { entries, notifyError, notifyErrorToastOnly } = await mount('/', '/home/u', { toastErrorOnly: undefined });
        await emit({ event_type: 'start', transfer_id: 't-fb', filename: 'x.bin', direction: 'upload' });
        await emit({ event_type: 'error', transfer_id: 't-fb', filename: 'x.bin', direction: 'upload', message: 'boom' });

        expect(entries.filter(e => e.status === 'error')).toHaveLength(1);
        expect(notifyErrorToastOnly).toHaveBeenCalledTimes(1);
        expect(notifyError).not.toHaveBeenCalled();
    });

    it('(e) error event then late start (invoke rejected first): the start adopts the finalized line, no second entry', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        const logId = 'log_race_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD x.bin' });
        controls.pendingFileLogIds.current.set('x.bin', [logId]);

        // invoke rejected before the backend's start: error arrives first...
        await emit({ event_type: 'error', transfer_id: 't-race', filename: 'x.bin', direction: 'upload', message: 'Restricted character "|" is not allowed by Jottacloud' });
        // ...then the late start arrives: it must not open a second line.
        await emit({ event_type: 'start', transfer_id: 't-race', filename: 'x.bin', direction: 'upload' });

        expect(entries).toHaveLength(1); // still exactly one entry for the file
        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].id).toBe(logId);
        // The restricted-char error is localized, not overwritten by a raw string.
        expect(errorEntries[0].message).toContain('error.restrictedChar');
        expect(errorEntries[0].message).toContain('|');
        expect(errorEntries[0].message).toContain('Jottacloud');
    });

    it('(f) a late start of ANOTHER transfer with the same filename opens its own line and leaves the earlier failure unchanged', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        const logId = 'log_f_1';
        entries.push({ id: logId, operation: 'UPLOAD', status: 'running', message: 'UPLOAD report.csv' });
        controls.pendingFileLogIds.current.set('report.csv', [logId]);

        // Transfer A fails before its start: the failure line is finalized.
        await emit({ event_type: 'error', transfer_id: 't-a', filename: 'report.csv', direction: 'upload', message: 'quota exceeded' });
        expect(entries.filter(e => e.status === 'error')).toHaveLength(1);

        // Transfer B, same filename, starts later: it must NOT adopt A's line.
        await emit({ event_type: 'start', transfer_id: 't-b', filename: 'report.csv', direction: 'upload' });
        expect(entries).toHaveLength(2); // A's failure line plus B's own new line
        expect(entries[0]).toMatchObject({ id: logId, status: 'error' });
        expect(entries[1].status).toBe('running');

        // B fails: its own line is updated, A's failure message is untouched.
        await emit({ event_type: 'error', transfer_id: 't-b', filename: 'report.csv', direction: 'upload', message: 'disk full' });
        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(2);
        expect(errorEntries[0]).toMatchObject({ id: logId });
        expect(errorEntries[0].message).toContain('quota exceeded');
        expect(errorEntries[0].message).not.toContain('disk full');
        expect(errorEntries[1].message).toContain('disk full');
    });

    it('(g) a terminal event reuses the target bound at start and never consumes another transfer\'s pending target', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        // Two same-named transfers registered their real targets, in order.
        controls.pendingFileTargetPaths.current.set('report.csv', ['/a/report.csv', '/b/report.csv']);

        // A starts: it consumes and binds the first target.
        await emit({ event_type: 'start', transfer_id: 't-a', filename: 'report.csv', direction: 'upload' });
        expect(controls.pendingFileTargetPaths.current.get('report.csv')).toEqual(['/b/report.csv']);

        // A fails before B starts: the terminal handler must reuse A's bound
        // target, not consume B's entry.
        await emit({ event_type: 'error', transfer_id: 't-a', filename: 'report.csv', direction: 'upload', message: 'boom' });
        expect(controls.pendingFileTargetPaths.current.get('report.csv')).toEqual(['/b/report.csv']);
        const aLine = entries.find(e => e.status === 'error');
        expect(aLine?.message).toContain('/a/report.csv');
        expect(aLine?.message).not.toContain('/b/report.csv');

        // B starts afterwards and still gets its own registered target.
        await emit({ event_type: 'start', transfer_id: 't-b', filename: 'report.csv', direction: 'upload' });
        expect(controls.pendingFileTargetPaths.current.get('report.csv')).toBeUndefined();
        const bStart = entries[entries.length - 1];
        expect(bStart.status).toBe('running');
        expect(bStart.message).toContain('/b/report.csv');
    });

    it('(h) two same-named transfers failing before their starts keep separate finalized lines; both late starts adopt their own', async () => {
        const { entries } = await mount('/', '/home/u');
        // A and B fail before their starts, same filename.
        await emit({ event_type: 'error', transfer_id: 't-a', filename: 'dup.bin', direction: 'upload', message: 'err-a' });
        await emit({ event_type: 'error', transfer_id: 't-b', filename: 'dup.bin', direction: 'upload', message: 'err-b' });
        expect(entries.filter(e => e.status === 'error')).toHaveLength(2);

        // Both late starts arrive: each adopts its own finalized line, no new
        // running entry is opened.
        await emit({ event_type: 'start', transfer_id: 't-a', filename: 'dup.bin', direction: 'upload' });
        await emit({ event_type: 'start', transfer_id: 't-b', filename: 'dup.bin', direction: 'upload' });
        expect(entries).toHaveLength(2);
        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(2);
        expect(errorEntries[0].message).toContain('err-a');
        expect(errorEntries[0].message).not.toContain('err-b');
        expect(errorEntries[1].message).toContain('err-b');
    });

    it('(i) a late start adopts its finalized line BEFORE consuming pending registrations (error A, register B, start A, start B)', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        const logA = 'log_i_a';
        entries.push({ id: logA, operation: 'UPLOAD', status: 'running', message: 'UPLOAD f.bin' });
        controls.pendingFileLogIds.current.set('f.bin', [logA]);
        controls.pendingFileTargetPaths.current.set('f.bin', ['/a/f.bin']);

        // A fails before its start: the failure line is finalized.
        await emit({ event_type: 'error', transfer_id: 't-a', filename: 'f.bin', direction: 'upload', message: 'err-a' });
        expect(entries.find(e => e.id === logA)?.status).toBe('error');

        // B registers the same filename afterwards.
        const logB = 'log_i_b';
        entries.push({ id: logB, operation: 'UPLOAD', status: 'running', message: 'UPLOAD f.bin' });
        controls.pendingFileLogIds.current.set('f.bin', [logB]);
        controls.pendingFileTargetPaths.current.set('f.bin', ['/b/f.bin']);

        // A's late start adopts A's finalized line and must NOT consume B's
        // pending registrations.
        await emit({ event_type: 'start', transfer_id: 't-a', filename: 'f.bin', direction: 'upload' });
        expect(entries).toHaveLength(2); // no new line for A
        expect(controls.pendingFileLogIds.current.get('f.bin')).toEqual([logB]);
        expect(controls.pendingFileTargetPaths.current.get('f.bin')).toEqual(['/b/f.bin']);

        // B's start then consumes exactly its own entries.
        await emit({ event_type: 'start', transfer_id: 't-b', filename: 'f.bin', direction: 'upload' });
        expect(controls.pendingFileLogIds.current.get('f.bin')).toBeUndefined();
        expect(controls.pendingFileTargetPaths.current.get('f.bin')).toBeUndefined();
        // B's terminal event names B's own bound target, not A's.
        await emit({ event_type: 'error', transfer_id: 't-b', filename: 'f.bin', direction: 'upload', message: 'err-b' });
        const bLine = entries.find(e => e.id === logB);
        expect(bLine?.status).toBe('error');
        expect(bLine?.message).toContain('/b/f.bin');
        expect(bLine?.message).not.toContain('/a/f.bin');
    });

    it('(j) a folder child\'s file_error keeps the event path and does not consume another same-named transfer\'s pending target', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        // The folder starts (aggregate id), a child gets file_start.
        await emit({ event_type: 'start', transfer_id: 'ul-folder-1', filename: 'docs', direction: 'upload' });
        // Another same-named transfer waits for its start with a pending target.
        controls.pendingFileTargetPaths.current.set('x.bin', ['/other/x.bin']);

        await emit({ event_type: 'file_start', transfer_id: 'ul-folder-1-0', filename: 'x.bin', path: '/src/x.bin', direction: 'upload' });
        await emit({ event_type: 'file_error', transfer_id: 'ul-folder-1-0', filename: 'x.bin', path: '/src/x.bin', direction: 'upload', message: 'boom' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/src/x.bin'); // the event path
        expect(errorEntries[0].message).not.toContain('/other/x.bin');
        // The other transfer's pending target was not consumed.
        expect(controls.pendingFileTargetPaths.current.get('x.bin')).toEqual(['/other/x.bin']);
    });

    it('(k) a folder download failure names the registered local destination, not the remote source of start.path', async () => {
        const { entries, controls } = await mount('/remote', '/home/u');
        // The caller registered the folder's local destination.
        controls.pendingFileTargetPaths.current.set('docs', ['/home/u/Downloads/docs']);

        // The backend sets the folder download's start.path to the remote source.
        await emit({ event_type: 'start', transfer_id: 'dl-folder-1', filename: 'docs', direction: 'download', path: '/remote/docs' });
        await emit({ event_type: 'error', transfer_id: 'dl-folder-1', filename: 'docs', direction: 'download', path: '/remote/docs', message: 'io error' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/home/u/Downloads/docs');
        expect(errorEntries[0].message).not.toContain('/remote/docs');
    });

    it('(l) a running transfer keeps its bound target across 100+ other start/complete cycles; its error does not consume another transfer\'s pending target', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        controls.pendingFileTargetPaths.current.set('a.bin', ['/a/a.bin']);
        await emit({ event_type: 'start', transfer_id: 't-a', filename: 'a.bin', direction: 'upload' });

        // 101 other targeted transfers start and complete while A runs.
        for (let i = 0; i < 101; i++) {
            controls.pendingFileTargetPaths.current.set(`f${i}.bin`, [`/x/f${i}.bin`]);
            await emit({ event_type: 'start', transfer_id: `t-${i}`, filename: `f${i}.bin`, direction: 'upload' });
            await emit({ event_type: 'complete', transfer_id: `t-${i}`, filename: `f${i}.bin`, direction: 'upload' });
        }

        // B registers the same filename as A while A is still running.
        controls.pendingFileTargetPaths.current.set('a.bin', ['/b/a.bin']);
        await emit({ event_type: 'error', transfer_id: 't-a', filename: 'a.bin', direction: 'upload', message: 'boom' });

        const aError = entries.filter(e => e.status === 'error').find(e => e.message.includes('boom'));
        expect(aError).toBeDefined();
        expect(aError!.message).toContain('/a/a.bin'); // A's own bound target
        expect(aError!.message).not.toContain('/b/a.bin');
        // B's pending target was not consumed by A's terminal event.
        expect(controls.pendingFileTargetPaths.current.get('a.bin')).toEqual(['/b/a.bin']);
    });

    it('(m) a pre-start download error names the registered local destination, not the event\'s remote path', async () => {
        const { entries, controls } = await mount('/remote', '/home/u');
        controls.pendingFileTargetPaths.current.set('docs', ['/home/u/Downloads/docs']);

        // The folder download's invoke failed before its start: the event
        // carries the remote source path.
        await emit({ event_type: 'error', transfer_id: 'dl-1', filename: 'docs', direction: 'download', path: '/remote/docs', message: 'io error' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/home/u/Downloads/docs');
        expect(errorEntries[0].message).not.toContain('/remote/docs');
        expect(controls.pendingFileTargetPaths.current.get('docs')).toBeUndefined();
    });

    it('(n) a failed folder-download child names the local destination mapped via the parent\'s root, not the remote path', async () => {
        const { entries, controls } = await mount('/remote', '/home/u');
        controls.pendingFileTargetPaths.current.set('docs', ['/home/u/Downloads/docs']);
        // Folder download start: path is the remote root, target binds local.
        await emit({ event_type: 'start', transfer_id: 'dl-folder-9', filename: 'docs', direction: 'download', path: '/remote/docs' });
        // The bulk backend reports the child's remote path in file events.
        await emit({ event_type: 'file_start', transfer_id: 'dl-folder-9-0', filename: 'f.txt', path: '/remote/docs/sub/f.txt', direction: 'download' });
        await emit({ event_type: 'file_error', transfer_id: 'dl-folder-9-0', filename: 'f.txt', path: '/remote/docs/sub/f.txt', direction: 'download', message: 'io error' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/home/u/Downloads/docs/sub/f.txt');
        expect(errorEntries[0].message).not.toContain('/remote/docs');
    });

    it('(o) the bound-target cap never evicts the binding of the transfer just started', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        // 101 live targeted transfers: the 101st start triggers the cap while
        // its own transferIdToLogId registration happens right after.
        for (let i = 0; i < 101; i++) {
            controls.pendingFileTargetPaths.current.set(`f${i}.bin`, [`/x/f${i}.bin`]);
            await emit({ event_type: 'start', transfer_id: `t-${i}`, filename: `f${i}.bin`, direction: 'upload' });
        }
        await emit({ event_type: 'error', transfer_id: 't-100', filename: 'f100.bin', direction: 'upload', message: 'boom' });
        const err = entries.filter(e => e.status === 'error').find(e => e.message.includes('boom'));
        expect(err).toBeDefined();
        expect(err!.message).toContain('/x/f100.bin'); // its own bound target survived the cap
    });

    it('(p) the cap never evicts a running transfer\'s binding: A keeps /a/report.csv across 100 live others and does not consume B\'s pending target', async () => {
        const { entries, controls } = await mount('/', '/home/u');
        // A is the first of 101 live targeted transfers.
        controls.pendingFileTargetPaths.current.set('report.csv', ['/a/report.csv']);
        await emit({ event_type: 'start', transfer_id: 't-a', filename: 'report.csv', direction: 'upload' });
        for (let i = 0; i < 100; i++) {
            controls.pendingFileTargetPaths.current.set(`g${i}.bin`, [`/x/g${i}.bin`]);
            await emit({ event_type: 'start', transfer_id: `t-${i}`, filename: `g${i}.bin`, direction: 'upload' });
        }
        // B registers the same filename while A is still running.
        controls.pendingFileTargetPaths.current.set('report.csv', ['/b/report.csv']);
        await emit({ event_type: 'error', transfer_id: 't-a', filename: 'report.csv', direction: 'upload', message: 'boom' });

        const aError = entries.filter(e => e.status === 'error').find(e => e.message.includes('boom'));
        expect(aError).toBeDefined();
        expect(aError!.message).toContain('/a/report.csv');
        expect(aError!.message).not.toContain('/b/report.csv');
        expect(controls.pendingFileTargetPaths.current.get('report.csv')).toEqual(['/b/report.csv']);
    });

    it('(n2) a child outside the folder keeps its own path, though its name begins with the folder\'s', async () => {
        const { entries, controls } = await mount('/remote', '/home/u');
        controls.pendingFileTargetPaths.current.set('docs', ['/home/u/Downloads/docs']);
        await emit({ event_type: 'start', transfer_id: 'dl-folder-9', filename: 'docs', direction: 'download', path: '/remote/docs' });
        await emit({ event_type: 'file_start', transfer_id: 'dl-folder-9-0', filename: 'f.txt', path: '/remote/docs2/f.txt', direction: 'download' });
        await emit({ event_type: 'file_error', transfer_id: 'dl-folder-9-0', filename: 'f.txt', path: '/remote/docs2/f.txt', direction: 'download', message: 'io error' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/remote/docs2/f.txt');
        expect(errorEntries[0].message).not.toContain('/home/u/Downloads');
    });

    it('(q) a batch download child\'s file_error maps the remote path onto the batch\'s bound local destination', async () => {
        const { entries, controls } = await mount('/remote', '/home/u');
        // App registers the batch's local destination under its "N files" label.
        controls.pendingFileTargetPaths.current.set('2 files', ['/home/u/Downloads/photos']);
        // Batch start: filename is the label, path is the first entry's remote folder.
        await emit({ event_type: 'start', transfer_id: 'dl-files-1', filename: '2 files', direction: 'download', path: '/remote/photos' });
        await emit({ event_type: 'file_start', transfer_id: 'dl-files-1-0', filename: 'a.jpg', path: '/remote/photos/a.jpg', direction: 'download' });
        await emit({ event_type: 'file_error', transfer_id: 'dl-files-1-0', filename: 'a.jpg', path: '/remote/photos/a.jpg', direction: 'download', message: 'io error' });

        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        expect(errorEntries[0].message).toContain('/home/u/Downloads/photos/a.jpg');
        expect(errorEntries[0].message).not.toContain('/remote/photos');
    });

    it('(r) a signed-URL secret in an error event is redacted from the log line and the toast', async () => {
        const { entries, toastErrorOnly } = await mount('/', '/home/u');
        await emit({
            event_type: 'error', transfer_id: 't-sec', filename: 'x.bin', direction: 'upload',
            message: 'Upload failed: https://cdn.example/x.bin?X-Amz-Signature=SECRETVALUE123&sig=TOPSECRET456&token=tok789',
        });
        const errorEntries = entries.filter(e => e.status === 'error');
        expect(errorEntries).toHaveLength(1);
        for (const secret of ['SECRETVALUE123', 'TOPSECRET456', 'tok789']) {
            expect(errorEntries[0].message).not.toContain(secret);
        }
        expect(errorEntries[0].message).toContain('[redacted]');
        expect(toastErrorOnly).toHaveBeenCalledTimes(1);
        const toastText = JSON.stringify(toastErrorOnly.mock.calls);
        for (const secret of ['SECRETVALUE123', 'TOPSECRET456', 'tok789']) {
            expect(toastText).not.toContain(secret);
        }
    });

    it('(s) the orphan queue/log path of a terminal error redacts credential params too (2 tracked children, one consumed, one orphan)', async () => {
        const { entries, transferQueue } = await mount('/', '/home/u');
        // Two children registered their own queue/log entries under the parent id.
        await emit({ event_type: 'file_start', transfer_id: 't-orphan', filename: 'f.bin', path: '/p/f.bin', direction: 'upload' });
        await emit({ event_type: 'file_start', transfer_id: 't-orphan', filename: 'g.bin', path: '/p/g.bin', direction: 'upload' });
        // g.bin's log entry is the one the orphan-log cleanup must update.
        const gId = entries.find(e => e.message.includes('/p/g.bin'))!.id;
        // The parent's terminal error carries a presigned URL.
        await emit({
            event_type: 'error', transfer_id: 't-orphan', filename: 'f.bin', path: '/p/f.bin', direction: 'upload',
            message: 'Upload failed: https://cdn.example/f.bin?X-Amz-Signature=ORPHANSECRET&sig=ZZZ9',
        });
        // Every queue failure call is redacted (the matched row and the orphans).
        const failText = JSON.stringify(transferQueue.failTransfer.mock.calls);
        expect(transferQueue.failTransfer.mock.calls.length).toBeGreaterThanOrEqual(2);
        expect(failText).not.toContain('ORPHANSECRET');
        expect(failText).not.toContain('ZZZ9');
        expect(failText).toContain('[redacted]');
        // The orphan-log cleanup branch ran: g.bin's entry was updated with
        // the sanitized message (f.bin's was consumed by the main path).
        const gLine = entries.find(e => e.id === gId);
        expect(gLine).toBeDefined();
        expect(gLine!.status).toBe('error');
        expect(gLine!.message).not.toContain('ORPHANSECRET');
        expect(gLine!.message).not.toContain('ZZZ9');
        expect(gLine!.message).toContain('[redacted]');
        const logText = entries.map(e => e.message).join('\n');
        expect(logText).not.toContain('ORPHANSECRET');
        expect(logText).not.toContain('ZZZ9');
    });
});

describe('transfer.resumeConnectConfirm plural', () => {
    const tr = (en.translations as unknown as Record<string, Record<string, string>>).transfer;
    it('count 1 and 2 render different strings in en', () => {
        expect(tr.resumeConnectConfirm_one).toBeDefined();
        expect(tr.resumeConnectConfirm_many).toBeDefined();
        expect(tr.resumeConnectConfirm_one).not.toBe(tr.resumeConnectConfirm_many);
        expect(tr.resumeConnectConfirm_one).toContain('{count}');
        expect(tr.resumeConnectConfirm_many).toContain('{count}');
    });
});

describe('a transfer that arrived although the server reported a problem', () => {
    it.each(['upload', 'download'])('shows the words of the server on the finished %s', async (direction) => {
        const { entries } = await mount('/srv', '/home/u');
        const transfer = { transfer_id: 'd1', filename: 'a.bin', direction };
        const delta_stats = { bytes_sent: 1, total_size: 2, speedup: 2 };
        await emit({ ...transfer, event_type: 'start' });
        const warning = 'remote rsync exited with code 23: Permission denied (13)';
        await emit({
            ...transfer, event_type: 'complete', message: '(3.0 MB via delta)',
            delta_stats: { ...delta_stats, warnings: [warning, 'second'] },
        });
        expect(entries[0].status).toBe('success');
        expect(entries[0].message).toContain('(3.0 MB via delta)');
        expect(entries[0].message.endsWith(`; ${warning}; second`)).toBe(true);

        await emit({ ...transfer, transfer_id: 'd2', event_type: 'start' });
        await emit({ ...transfer, transfer_id: 'd2', event_type: 'complete', message: '(3.0 MB via delta)', delta_stats });
        expect(entries[1].message.endsWith('(3.0 MB via delta)')).toBe(true);
    });
});
