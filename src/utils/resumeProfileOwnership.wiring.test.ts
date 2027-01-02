// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { noteUnlock, unlockCount, unlocksSettled } from './unlockCount';
import { unlockUser } from './userPartitions';
import english from '../i18n/locales/en.json';
import { createRoot } from 'react-dom/client';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { isLoginRelativeScope, profileOverlayScope, restoredTransferCryptScope, restoredTransferRequiresOverlay } from './cryptScope';
import { displayPathForRestore } from './transferQueueJournal';
import { formatTransferErrorReason } from './transferErrorClassifier';
import { useResumeProfileGuard } from '../hooks/useResumeProfileGuard';
import { savedCredentialOf, savedPasswordStaysInRust } from './savedCredentialConnect';
import type { FtpSession } from '../types';

vi.mock('@tauri-apps/api/core', async importOriginal => ({ ...(await importOriginal<typeof import('@tauri-apps/api/core')>()), invoke: vi.fn(async () => ({})) }));

function block(start: string, end: string) {
    const a = app.indexOf(start);
    const b = app.indexOf(end, a);
    if (a < 0 || b < 0) throw new Error(`Missing resume block: ${start}`);
    return app.slice(a, b);
}

const connectCode = (await transformWithOxc(block('  const connectSavedProfileForResume =', '  // A resume on a session'), 'resume-connect.ts')).code;
type Session = Pick<FtpSession, 'id' | 'savedServerId' | 'status' | 'cryptOverlay'>;
const host = document.createElement('div');
const root = createRoot(host);
afterEach(async () => { await act(async () => root.render(null)); });

async function fixture() {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    let current = { isConnected: true, activeSessionId: 'A', sessions: [{ id: 'A', savedServerId: 'profile-A', status: 'connected' }] as Session[] };
    let guard!: ReturnType<typeof useResumeProfileGuard>;
    function Probe() {
        guard = useResumeProfileGuard(current.isConnected, current.sessions, current.activeSessionId);
        return null;
    }
    async function render(next: typeof current) {
        current = next;
        await act(async () => root.render(createElement(Probe)));
    }
    await render(current);
    const readFromOriginalRender = guard.isLiveOnProfile;
    const connectToFtp = vi.fn(async () => undefined);
    const switchSession = vi.fn(async () => undefined);
    const notify = { info: vi.fn(), error: vi.fn() };
    const context = {
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder: async () => null, sessions: current.sessions, isLiveOnProfile: readFromOriginalRender, waitForLiveProfile: guard.waitForLiveProfile, connectToFtp, switchSession,
        setQuickConnectDirs: vi.fn(), setShowConnectionScreen: vi.fn(), setShowRemotePanel: vi.fn(), setShowLocalPreview: vi.fn(), setIsConnected: vi.fn(),
        notify, t: (s: string) => s, isOAuthProvider: () => false, isFourSharedProvider: () => false,
        savedPasswordStaysInRust, savedCredentialOf,
        getCredentialWithRetry: async () => 'fixture', logger: { error: vi.fn() }, isConnectCancelledError: () => false,
    };
    const connect = new Function(...Object.keys(context), `${connectCode}; return connectSavedProfileForResume;`)(...Object.values(context));
    return { connect, connectToFtp, switchSession, notify, render, readFromOriginalRender, waitForLiveProfile: guard.waitForLiveProfile, current };
}

it('refuses resume when a swallowed connect failure leaves another profile active', async () => {
    const f = await fixture();
    await expect(f.connect({ id: 'profile-B', name: 'B', host: 'b.invalid', username: 'fixture', protocol: 'ftp' }, false)).resolves.toBe(false);
    expect(f.connectToFtp).toHaveBeenCalledOnce();
    expect(f.readFromOriginalRender('profile-A')).toBe(true);
});

it('reads the newly committed session after connecting, not the original render', async () => {
    const f = await fixture();
    f.connectToFtp.mockImplementation(async () => {
        await f.render({ isConnected: true, activeSessionId: 'B', sessions: [{ id: 'B', savedServerId: 'profile-B', status: 'connected' }] });
    });
    await expect(f.connect({ id: 'profile-B', name: 'B', host: 'b.invalid', username: 'fixture', protocol: 'ftp' }, false)).resolves.toBe(true);
    expect(f.readFromOriginalRender('profile-A')).toBe(false);
});

it('refuses a cached session even if its profile and active tab match', async () => {
    const f = await fixture();
    await f.render({ isConnected: true, activeSessionId: 'B', sessions: [{ id: 'B', savedServerId: 'profile-B', status: 'cached' }] });
    expect(f.readFromOriginalRender('profile-B')).toBe(false);
});

it('waits for the successful tab commit instead of refusing a still-pending React update', async () => {
    const f = await fixture();
    let settled = false;
    const pending = f.waitForLiveProfile('profile-B').then(live => { settled = true; return live; });
    await Promise.resolve();
    expect(settled).toBe(false);
    await f.render({ isConnected: true, activeSessionId: 'B', sessions: [{ id: 'B', savedServerId: 'profile-B', status: 'connected' }] });
    await expect(pending).resolves.toBe(true);
    expect(app).toContain('useResumeProfileGuard(isConnected, sessions, activeSessionId)');
});

it('refuses pending resumes when the owning app unmounts', async () => {
    const f = await fixture();
    const pending = f.waitForLiveProfile('profile-B');
    await act(async () => root.render(null));
    await expect(pending).resolves.toBe(false);
    expect(f.readFromOriginalRender('profile-A')).toBe(false);
});

it('keeps restored flags and callbacks untouched when the connect did not establish ownership', async () => {
    const source = block('      const ok = await connectSavedProfileForResume(profile, false);', '\n    }\n    if (ended) notify.error(');
    const code = (await transformWithOxc(`for (const profileId of ['profile-B']) { ${source} }`, 'resume-dispatch.ts')).code;
    const clearRestoredFlags = vi.fn();
    const fireRetryCallbacks = vi.fn();
    const ctx = { unlockCount, unlocks: unlockCount(), ended: false, profile: { id: 'profile-B' }, groupIds: ['restored'], connectSavedProfileForResume: async () => true,
        isLiveOnProfile: () => false, resumeOwnedEntries: vi.fn(), transferQueue: { clearRestoredFlags }, fireRetryCallbacks };
    await new Function(...Object.keys(ctx), `return (async () => { ${code} })();`)(...Object.values(ctx));
    expect(clearRestoredFlags).not.toHaveBeenCalled();
    expect(fireRetryCallbacks).not.toHaveBeenCalled();
});

// CodeRabbit on #1774: the retry takes the unlock count when it starts. Started
// a microtask later, it took an unlock that came in between for an old one.
it('starts a resumed retry in the turn of its checks, and none on a profile that is not live', async () => {
    const source = block('  const fireRetryCallbacks =', '  const { isLiveOnProfile, waitForLiveProfile } =');
    const code = (await transformWithOxc(source, 'resume-callback.ts')).code;
    const seen: number[] = [];
    const failed = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    let live = true;
    const context = { retryCallbacksRef: { current: new Map<string, () => unknown>([
        ['throws', () => { throw new Error('broken row'); }], ['entry', () => { seen.push(unlockCount()); }],
    ]) }, isLiveOnProfile: () => live };
    const fire = new Function(...Object.keys(context), `${code}; return fireRetryCallbacks;`)(...Object.values(context));
    const clicked = unlockCount();
    fire(['throws', 'entry'], 'profile-B');
    noteUnlock();
    await vi.waitFor(() => expect(failed).toHaveBeenCalledOnce());
    failed.mockRestore();
    expect(seen).toEqual([clicked]);
    live = false;
    fire(['entry'], 'profile-B');
    await Promise.resolve();
    expect(seen).toEqual([clicked]);
});

it('waits for the overlay commit before resuming an enabled crypt profile', async () => {
    const f = await fixture();
    let connected!: () => void;
    const reached = new Promise<void>(resolve => { connected = resolve; });
    const session = { id: 'B', savedServerId: 'profile-B', status: 'connected' as const };
    f.connectToFtp.mockImplementation(async () => {
        await f.render({ isConnected: true, activeSessionId: 'B', sessions: [session] });
        connected();
    });
    let settled = false;
    const pending = f.connect({ id: 'profile-B', name: 'B', host: 'b.invalid', username: 'fixture', protocol: 'ftp',
        aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' } }, true).then((ready: boolean) => { settled = true; return ready; });
    await reached;
    await Promise.resolve();
    expect(settled).toBe(false);
    await f.render({ isConnected: true, activeSessionId: 'B', sessions: [{ ...session,
        cryptOverlay: { vaultId: 'vault-B', kind: 'aerocrypt', remoteScope: '/vault' } }] });
    await expect(pending).resolves.toBe(true);
});

it('keeps an enabled overlay pending if activation never succeeds', async () => {
    const f = await fixture();
    await f.render({ isConnected: true, activeSessionId: 'B', sessions: [{ id: 'B', savedServerId: 'profile-B', status: 'connected' }] });
    vi.useFakeTimers();
    try {
        const pending = f.waitForLiveProfile('profile-B', true);
        await vi.advanceTimersByTimeAsync(30_000);
        await expect(pending).resolves.toBe(false);
        expect(f.readFromOriginalRender('profile-B', true)).toBe(false);
    } finally { vi.useRealTimers(); }
});

it('captures a backend generation only while the intended profile stays ready', async () => {
    const source = block('  const retryRestoredEntry =', '  // Queues the restorable entries');
    const code = (await transformWithOxc(source, 'restored-entry.ts')).code;
    const downloadFile = vi.fn(async () => true);
    const failTransfer = vi.fn();
    const completeTransfer = vi.fn();
    let live = true;
    const ctx = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, queuedTargetGuard: () => () => {}, snapshotQueuedTarget: () => ({}), QueuedTargetChangedError: Error, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, transferQueue: { getItemNow: () => ({ status: 'pending' }), startTransfer: vi.fn(), failTransfer, completeTransfer },
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder: async () => null, loadSavedServerProfiles: async () => [{ id: 'profile-A' }], isLiveOnProfile: () => live,
        invoke: vi.fn(async () => { live = false; return 7; }), downloadFile, uploadFile: vi.fn(),
        parentDir: () => '/local', batchCancelledRef: { current: false }, notify: { error: vi.fn(), errorToastOnly: vi.fn() }, toastError: vi.fn(), showToastNotifications: true, withoutErrorTag: (s: string) => s, t: (s: string) => s,
        humanLog: { logRaw: vi.fn() }, displayPathForRestore, formatTransferErrorReason, isCancelledTransferError: () => false };
    const retry = new Function(...Object.keys(ctx), `${code}; return retryRestoredEntry;`)(...Object.values(ctx));
    await retry('entry', { direction: 'download', profile_id: 'profile-A', filename: 'f.txt', remote_path: '/f.txt', local_path: '/local/f.txt' });
    expect(downloadFile).not.toHaveBeenCalled();
    expect(completeTransfer).not.toHaveBeenCalled();
    expect(failTransfer).toHaveBeenCalledWith('entry', expect.stringContaining('CONNECTION_CHANGED'));
    // Pre-transfer failure (before downloadFile): exactly one error line, not zero.
    expect(ctx.humanLog.logRaw).toHaveBeenCalledTimes(1);
    expect(ctx.humanLog.logRaw.mock.calls[0][0]).toBe('activity.download_error_reason');
    expect(ctx.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(ctx.notify.error).not.toHaveBeenCalled();
});

it('connects a plaintext resume on an encrypted profile without waiting for a vault', async () => {
    const f = await fixture();
    f.connectToFtp.mockImplementation(async () => {
        await f.render({ isConnected: true, activeSessionId: 'B', sessions: [{ id: 'B', savedServerId: 'profile-B', status: 'connected' }] });
    });
    await expect(f.connect({ id: 'profile-B', name: 'B', host: 'b.invalid', username: 'u', protocol: 'ftp',
        initialPath: '/public', aeroCryptOverlay: { enabled: true, remoteScope: '/vault' } }, false)).resolves.toBe(true);
});

it('resumes plaintext siblings immediately while encrypted entries wait for their own overlay', async () => {
    const source = block('      const resumeOwnedEntries =', '      if (isLiveOnProfile(profileId))');
    const code = (await transformWithOxc(source, 'resume-owned-entries.ts')).code;
    let unlock!: (ready: boolean) => void;
    const encrypted = new Promise<boolean>(resolve => { unlock = resolve; });
    const fireRetryCallbacks = vi.fn();
    const clearRestoredFlags = vi.fn();
    const ctx = { unlockCount, unlocksSettled, unlocks: unlockCount(), ended: false, groupIds: ['crypt', 'plain'], profileId: 'A', profile: { name: 'A', username: 'u', aeroCryptOverlay: { enabled: true, remoteScope: '/vault' } },
        journalDescriptorsRef: { current: new Map([['crypt', { remote_path: '/vault/opaque' }], ['plain', { remote_path: '/public/f.txt' }]]) },
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder: async () => null, waitForLiveProfile: (_id: string, crypt: boolean) => crypt ? encrypted : Promise.resolve(true),
        transferQueue: { clearRestoredFlags }, logResume: vi.fn(), fireRetryCallbacks };
    const resume = new Function(...Object.keys(ctx), `${code}; return resumeOwnedEntries;`)(...Object.values(ctx));
    const pending = resume();
    // The login folder is asked first; the encrypted entry is still waiting.
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(fireRetryCallbacks.mock.calls).toEqual([[['plain'], 'A', false]]);
    expect(clearRestoredFlags).toHaveBeenCalledWith(['plain']);
    unlock(true);
    await pending;
    expect(fireRetryCallbacks).toHaveBeenLastCalledWith(['crypt'], 'A', true);
});

// The lock is possible with interrupted transfers in the queue, so a Resume can
// come with the encrypted folder closed by hand on the connection in use.
it('starts nothing of a folder locked by hand, and sends it through the overlay once it is open again', async () => {
    const f = await fixture();
    const overlay = { vaultId: 'vault-A', kind: 'aerocrypt' as const, remoteScope: '/vault' };
    let sessions: Session[] = [{ id: 'A', savedServerId: 'profile-A', status: 'connected', cryptOverlay: overlay }];
    const show = async (next: Session[]) => { sessions = next; await f.render({ isConnected: true, activeSessionId: 'A', sessions }); };
    await show(sessions);
    // The lock of the page, as App.tsx records it on the tab.
    const lockCode = (await transformWithOxc(block('  const lockSessionCryptOverlay =', '  const cryptOverlaySentinel ='), 'lock-session.ts')).code;
    const locked: Session[][] = [];
    new Function('setSessions', 'sessionMatches', `${lockCode}; return lockSessionCryptOverlay;`)(
        (update: (prev: Session[]) => Session[]) => { locked.push(update(sessions)); }, (session: Session, match: { sessionId?: string }) => session.id === match.sessionId,
    )({ sessionId: 'A' });
    await show(locked[0]);

    const code = (await transformWithOxc(block('  const resumeRestoredTransfers =', '  // Two-level cancel:'), 'resume-locked.ts')).code;
    const fireRetryCallbacks = vi.fn();
    const clearRestoredFlags = vi.fn();
    const notify = { error: vi.fn() };
    const ctx = { unlockCount, unlocksSettled, groupIdsByProfileId: () => [{ profileId: 'profile-A', ids: ['row'] }], isConnected: true,
        journalDescriptorsRef: { current: new Map([['row', { remote_path: '/vault/f.txt' }]]) },
        loadSavedServerProfiles: async () => [{ id: 'profile-A', name: 'A', username: 'u', aeroCryptOverlay: { enabled: true, remoteScope: '/vault' } }],
        restoredTransferLoginFolder: async () => null, restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path,
        isLiveOnProfile: f.readFromOriginalRender, waitForLiveProfile: f.waitForLiveProfile, setConfirmDialog: vi.fn(), connectSavedProfileForResume: vi.fn(),
        transferQueue: { clearRestoredFlags }, logResume: vi.fn(), fireRetryCallbacks, notify, t: (key: string) => key };
    const resume = new Function(...Object.keys(ctx), `${code}; return resumeRestoredTransfers;`)(...Object.values(ctx));
    vi.useFakeTimers();
    try {
        const pending = resume(['row']);
        await vi.advanceTimersByTimeAsync(29_000);
        expect(notify.error).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(1_000);
        await pending;
    } finally { vi.useRealTimers(); }
    expect(fireRetryCallbacks).not.toHaveBeenCalled();
    expect(clearRestoredFlags).not.toHaveBeenCalled();
    expect(notify.error).toHaveBeenCalledExactlyOnceWith('transfer.restoredQueueTitle', 'transfer.queuedOverlayChanged');

    // A new Resume waits, and goes on when the folder opens.
    const again = resume(['row']);
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(fireRetryCallbacks).not.toHaveBeenCalled();
    await show([{ ...sessions[0], cryptOverlay: overlay }]);
    await again;
    expect(fireRetryCallbacks).toHaveBeenCalledExactlyOnceWith(['row'], 'profile-A', true);
});

// #1774 CodeRabbit: an unlock lets the open connection write again, so what was
// clicked before the lock must not start after it.
it('leaves a restored row for a new Resume when the app was unlocked while it waited', async () => {
    const code = (await transformWithOxc(block('      const resumeOwnedEntries =', '      if (isLiveOnProfile(profileId))'), 'resume-unlock.ts')).code;
    const transferQueue = { clearRestoredFlags: vi.fn() };
    const fireRetryCallbacks = vi.fn();
    const ctx = { unlockCount, unlocksSettled, unlocks: unlockCount(), ended: false, groupIds: ['plain'], profileId: 'A', profile: { name: 'A', username: 'u' },
        journalDescriptorsRef: { current: new Map([['plain', { remote_path: '/public/f.txt' }]]) },
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder: async () => null,
        waitForLiveProfile: async () => { noteUnlock(); return true; }, transferQueue, logResume: vi.fn(), fireRetryCallbacks };
    await new Function(...Object.keys(ctx), `${code}; return resumeOwnedEntries;`)(...Object.values(ctx))();
    expect(fireRetryCallbacks).not.toHaveBeenCalled();
    expect(transferQueue.clearRestoredFlags).not.toHaveBeenCalled();
});

// Bam on #1774: a Resume covers several servers, and the count was taken anew
// for each, so a group reached after the unlock started without a new click.
describe('a Resume of several servers', () => {
    const resumeAll = async (order: (string | null)[], answer: 'cancel' | 'connect', unlock: boolean, wait: () => boolean | Promise<boolean> = () => true, connect: () => boolean = () => true, encrypted = false, rows = 1, screen = new Set(['A'])) => {
        const source = block('  const resumeRestoredTransfers =', '  // Two-level cancel:');
        const code = (await transformWithOxc(source, 'resume-all.ts')).code;
        const live = screen;
        const fired: string[] = [];
        const ctx = { unlockCount, unlocksSettled, groupIdsByProfileId: () => order.map(id => ({ profileId: id, ids: Array(rows).fill(`row-${id}`) })),
            journalDescriptorsRef: { current: new Map(order.map(id => [`row-${id}`, { remote_path: '/f' }])) }, isConnected: true,
            loadSavedServerProfiles: async () => [{ id: 'A', name: 'A' }, { id: 'B', name: 'B' }], isLiveOnProfile: (id: string) => live.has(id),
            restoredTransferLoginFolder: async () => null, restoredTransferCryptScope: async () => null, restoredTransferRequiresOverlay: async () => false,
            placeRemote: async (path: string) => path, waitForLiveProfile: async () => wait(),
            snapshotQueuedTarget: () => ({}), isQuickConnectServer: async () => true, quickConnectRefusal: () => 'refused',
            connectSavedProfileForResume: async (profile: { id: string }) => { live.clear(); live.add(profile.id); return connect(); },
            setConfirmDialog: (dialog: { onConfirm: () => void; onCancel: () => void } | null) => {
                if (!dialog) return;
                // The app is locked and unlocked while the dialog is open.
                if (unlock) noteUnlock();
                if (answer === 'connect') dialog.onConfirm(); else dialog.onCancel();
            },
            transferQueue: { clearRestoredFlags: vi.fn() }, logResume: vi.fn(), fireRetryCallbacks: (ids: string[]) => { fired.push(...ids); },
            notify: { error: vi.fn() }, t: (key: string) => key };
        Object.assign(ctx, { restoredTransferRequiresOverlay: async () => encrypted });
        await new Function(...Object.keys(ctx), `${code}; return resumeRestoredTransfers;`)(...Object.values(ctx))(order.map(id => `row-${id}`));
        return { fired, errors: ctx.notify.error.mock.calls };
    };
    const said = [['transfer.restoredQueueTitle', 'transfer.resumeEndedByUnlock']];

    it('starts no group left when the first dialog was cancelled after an unlock', async () => {
        expect(await resumeAll(['B', 'A'], 'cancel', true)).toEqual({ fired: [], errors: said });
        expect(await resumeAll(['B', null], 'cancel', true)).toEqual({ fired: [], errors: said });
    });
    // Greptile on #1774: the overlay stayed locked after the unlock, the wait
    // ran out, and the row stayed where it was without a word.
    it('says that a row was not started when the wait ran out after an unlock', async () => {
        expect(await resumeAll(['A'], 'cancel', false, () => { noteUnlock(); return false; })).toEqual({ fired: [], errors: said });
        expect(await resumeAll(['B'], 'connect', false, undefined, () => { noteUnlock(); return false; })).toEqual({ fired: [], errors: said });
    });
    // Seen live before 4.3.0: a profile that opens outside its encrypted folder
    // does not unlock it at connect, and the rows stayed there without a word.
    it('says once why the rows of a server were not started when its overlay stayed locked', async () => {
        const locked = [['transfer.restoredQueueTitle', 'transfer.queuedOverlayChanged']];
        expect(await resumeAll(['A'], 'cancel', false, () => false, undefined, true, 3)).toEqual({ fired: [], errors: locked });
        expect(await resumeAll(['B'], 'connect', false, () => false, undefined, true)).toEqual({ fired: [], errors: locked });
    });
    it('says that the connection changed when the server is no longer the one on screen', async () => {
        const left = [['transfer.restoredQueueTitle', 'toast.remoteTargetChanged']];
        for (const encrypted of [true, false]) {
            const screen = new Set(['A']);
            const leaves = () => { screen.clear(); return false; };
            expect(await resumeAll(['A'], 'cancel', false, leaves, undefined, encrypted, 3, screen)).toEqual({ fired: [], errors: left });
        }
    });
    // CodeRabbit on #1774: an account switch ends the Resume as well, and the
    // message named only the lock.
    it('says so when the account was switched while a row waited for its overlay', async () => {
        const switching = async () => { await unlockUser(2, 'pass'); return true; };
        expect(await resumeAll(['A'], 'cancel', false, switching)).toEqual({ fired: [], errors: said });
        expect(english.translations.transfer.resumeEndedByUnlock).toMatch(/unlocked or the account was switched/);
    });
    it('goes on to the next group when nothing was unlocked', async () => {
        expect(await resumeAll(['B', 'A'], 'cancel', false)).toEqual({ fired: ['row-A'], errors: [] });
        expect(await resumeAll(['B', null], 'cancel', false)).toEqual({ fired: ['row-null'], errors: [] });
    });
    it('takes the answer to the dialog as a click for its own group only', async () => {
        expect(await resumeAll(['B', null], 'connect', true)).toEqual({ fired: ['row-B'], errors: said });
        expect(await resumeAll(['B', null], 'connect', false)).toEqual({ fired: ['row-B', 'row-null'], errors: [] });
    });
});

// 'during a sync': Greptile on #1774. The row waited behind a sync run; it is
// not lost, it fails with its reason and stays there for a Retry.
it.each(['during a sync, before', 'before', 'after'] as const)('does not send a restored entry clicked before an unlock that came %s it was handed over', async when => {
    const code = (await transformWithOxc(block('  const retryRestoredEntry =', '  // Queues the restorable entries'), 'retry-unlock.ts')).code;
    let sent = 0;
    // The transfer checks what it is given right before it reads its target.
    const downloadFile = vi.fn(async (...args: unknown[]) => {
        if (when === 'after') noteUnlock();
        (args[8] as () => void)();
        sent += 1;
        return true;
    });
    const failTransfer = vi.fn();
    const syncRunnerPendingRef: { current: Promise<void> | null } = { current: null };
    if (when === 'during a sync, before') syncRunnerPendingRef.current = Promise.resolve().then(() => { noteUnlock(); syncRunnerPendingRef.current = null; });
    const ctx = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, queuedTargetGuard: () => () => {}, snapshotQueuedTarget: () => ({}), QueuedTargetChangedError: Error,
        syncCancelPendingRef: { current: null }, syncRunnerPendingRef, stopCountRef: { current: 0 },
        transferQueue: { getItemNow: () => ({ status: 'pending' }), startTransfer: vi.fn(), failTransfer, completeTransfer: vi.fn() },
        loadSavedServerProfiles: async () => { if (when === 'before') noteUnlock(); return [{ id: 'A', username: 'u' }]; },
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder: async () => null, isLiveOnProfile: () => true,
        invoke: vi.fn(async () => 17), downloadFile, uploadFile: vi.fn(), parentDir: () => '/local', batchCancelledRef: { current: false },
        notify: { errorToastOnly: vi.fn() }, t: (key: string) => key, humanLog: { logRaw: vi.fn() }, displayPathForRestore, formatTransferErrorReason, isCancelledTransferError: () => false };
    const retry = new Function(...Object.keys(ctx), `${code}; return retryRestoredEntry;`)(...Object.values(ctx));
    await retry('entry', { direction: 'download', profile_id: 'A', filename: 'f', remote_path: '/public/f', local_path: '/local/f' });
    // Known before the transfer is entered, it asks no overwrite question.
    expect(downloadFile).toHaveBeenCalledTimes(when === 'after' ? 1 : 0);
    expect(sent).toBe(0);
    expect(failTransfer).toHaveBeenCalledWith('entry', expect.stringContaining('toast.remoteTargetChanged'));
    expect(ctx.notify.errorToastOnly).toHaveBeenCalledOnce();
});

it('retries an out-of-scope entry with backend profile identity but without requiring crypt', async () => {
    const code = (await transformWithOxc(block('  const retryRestoredEntry =', '  // Queues the restorable entries'), 'retry-plaintext.ts')).code;
    const downloadFile = vi.fn(async () => true);
    const ctx = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, queuedTargetGuard: () => () => {}, snapshotQueuedTarget: () => ({}), QueuedTargetChangedError: Error, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, transferQueue: { getItemNow: () => ({ status: 'pending' }), startTransfer: vi.fn(), failTransfer: vi.fn(), completeTransfer: vi.fn() },
        loadSavedServerProfiles: async () => [{ id: 'A', username: 'u', aeroCryptOverlay: { enabled: true, remoteScope: '/vault' } }],
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder: async () => null, isLiveOnProfile: (_id: string, requireOverlay: boolean) => !requireOverlay,
        invoke: vi.fn(async () => 17), downloadFile, uploadFile: vi.fn(), parentDir: () => '/local',
        batchCancelledRef: { current: false }, notify: { error: vi.fn(), errorToastOnly: vi.fn() }, toastError: vi.fn(), showToastNotifications: true, withoutErrorTag: (s: string) => s, t: (s: string) => s, humanLog: { logRaw: vi.fn() }, displayPathForRestore, formatTransferErrorReason, isCancelledTransferError: () => false };
    const retry = new Function(...Object.keys(ctx), `${code}; return retryRestoredEntry;`)(...Object.values(ctx));
    await retry('entry', { direction: 'download', profile_id: 'A', filename: 'f', remote_path: '/public/f', local_path: '/local/f' });
    expect(downloadFile).toHaveBeenCalledWith('/public/f', 'f', '/local', false, undefined, false, 'throw', { profileId: 'A', generation: 17, requireOverlay: false, cryptScope: '/vault' }, expect.any(Function));
    expect(ctx.transferQueue.completeTransfer).toHaveBeenCalledWith('entry');
    expect(ctx.transferQueue.failTransfer).not.toHaveBeenCalled();
});

// #1523 Greptile: the backend compares the active overlay's absolute anchor,
// and an SFTP profile's `docs` is `~/docs`, which only the session places.
// Unplaced, every restored retry under it was refused.
it('places a scope under the login folder through the live session before a restored retry', async () => {
    const helper = (await transformWithOxc(block('  const restoredTransferLoginFolder =', '  const getEnabledProfileOverlay ='), 'login-folder.ts')).code;
    const code = (await transformWithOxc(block('  const retryRestoredEntry =', '  // Queues the restorable entries'), 'retry-login.ts')).code;
    const invoke = vi.fn(async (cmd: string) => (cmd === 'provider_login_folder' ? '/home/u' : 23));
    const restoredTransferLoginFolder = new Function('invoke', 'isLoginRelativeScope', 'profileOverlayScope',
        `${helper}; return restoredTransferLoginFolder;`)(invoke, isLoginRelativeScope, profileOverlayScope);
    const profile = { id: 'S', username: 'u', protocol: 'sftp', initialPath: 'docs', aeroCryptOverlay: { enabled: true, remoteScope: '' } };
    const run = async (remotePath: string) => {
        const downloadFile = vi.fn(async (..._args: unknown[]) => true);
        const ctx = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, queuedTargetGuard: () => () => {}, snapshotQueuedTarget: () => ({}), QueuedTargetChangedError: Error, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, transferQueue: { getItemNow: () => ({ status: 'pending' }), startTransfer: vi.fn(), failTransfer: vi.fn(), completeTransfer: vi.fn() },
            loadSavedServerProfiles: async () => [profile],
            restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder, isLiveOnProfile: () => true,
            invoke, downloadFile, uploadFile: vi.fn(), parentDir: () => '/local',
            batchCancelledRef: { current: false }, notify: { error: vi.fn(), errorToastOnly: vi.fn() }, toastError: vi.fn(), showToastNotifications: true, withoutErrorTag: (s: string) => s, t: (s: string) => s, humanLog: { logRaw: vi.fn() }, displayPathForRestore, formatTransferErrorReason, isCancelledTransferError: () => false };
        const retry = new Function(...Object.keys(ctx), `${code}; return retryRestoredEntry;`)(...Object.values(ctx));
        await retry('entry', { direction: 'download', profile_id: 'S', filename: 'f', remote_path: remotePath, local_path: '/local/f' });
        expect(ctx.transferQueue.failTransfer).not.toHaveBeenCalled();
        return downloadFile.mock.calls[0]?.[7];
    };
    expect(await run('/home/u/docs/opaque')).toEqual({ profileId: 'S', generation: 23, requireOverlay: true, cryptScope: '/home/u/docs' });
    // Beside the island the file is plaintext, read against the same placed anchor.
    expect(await run('/home/u/public/f')).toEqual({ profileId: 'S', generation: 23, requireOverlay: false, cryptScope: '/home/u/docs' });
    expect(invoke).toHaveBeenCalledWith('provider_login_folder');
});

it('asks the session for no login folder when the scope is absolute', async () => {
    const helper = (await transformWithOxc(block('  const restoredTransferLoginFolder =', '  const getEnabledProfileOverlay ='), 'login-folder-abs.ts')).code;
    const invoke = vi.fn(async () => '/home/u');
    const restoredTransferLoginFolder = new Function('invoke', 'isLoginRelativeScope', 'profileOverlayScope',
        `${helper}; return restoredTransferLoginFolder;`)(invoke, isLoginRelativeScope, profileOverlayScope);
    expect(await restoredTransferLoginFolder({ protocol: 'sftp', initialPath: '/srv', aeroCryptOverlay: { enabled: true, remoteScope: '' } })).toBeNull();
    expect(await restoredTransferLoginFolder({ protocol: 'ftp', initialPath: '/srv', aeroCryptOverlay: { enabled: true, remoteScope: '' } })).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
    // #202: FTP opens a relative Remote Path under the login folder too, so
    // its `docs` is `~/docs` and the session is asked where that is.
    expect(await restoredTransferLoginFolder({ protocol: 'ftp', initialPath: 'docs', aeroCryptOverlay: { enabled: true, remoteScope: '' } })).toBe('/home/u');
    expect(invoke).toHaveBeenCalledWith('provider_login_folder');
    // A session that cannot report it leaves the scope unplaced (fail closed).
    const failing = vi.fn(async () => { throw new Error('no session'); });
    const unplaced = new Function('invoke', 'isLoginRelativeScope', 'profileOverlayScope',
        `${helper}; return restoredTransferLoginFolder;`)(failing, isLoginRelativeScope, profileOverlayScope);
    expect(await unplaced({ protocol: 'scp', initialPath: 'docs', aeroCryptOverlay: { enabled: true, remoteScope: '' } })).toBeNull();
});

// #1523 CodeRabbit: the resume read the requirement against an unplaced
// `~/docs`, where every path counts as inside, so a plaintext entry beside the
// island waited for a vault that never armed and was skipped after 30 s.
it('resumes a plaintext entry beside an island under the login folder without waiting for its overlay', async () => {
    const code = (await transformWithOxc(block('      const resumeOwnedEntries =', '      if (isLiveOnProfile(profileId))'), 'resume-login.ts')).code;
    const helper = (await transformWithOxc(block('  const restoredTransferLoginFolder =', '  const getEnabledProfileOverlay ='), 'resume-login-folder.ts')).code;
    const invoke = vi.fn(async (cmd: string) => (cmd === 'provider_login_folder' ? '/home/u' : undefined));
    const restoredTransferLoginFolder = new Function('invoke', 'isLoginRelativeScope', 'profileOverlayScope',
        `${helper}; return restoredTransferLoginFolder;`)(invoke, isLoginRelativeScope, profileOverlayScope);
    const fireRetryCallbacks = vi.fn();
    const waitForLiveProfile = vi.fn(async (_id: string, crypt: boolean) => !crypt);
    const ctx = { unlockCount, unlocksSettled, unlocks: unlockCount(), ended: false, groupIds: ['crypt', 'plain'], profileId: 'S',
        profile: { name: 'S', username: 'u', protocol: 'sftp', initialPath: 'docs', aeroCryptOverlay: { enabled: true, remoteScope: '' } },
        journalDescriptorsRef: { current: new Map([['crypt', { remote_path: '/home/u/docs/opaque' }], ['plain', { remote_path: '/home/u/public/f.txt' }]]) },
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: async (path: string) => path, restoredTransferLoginFolder, waitForLiveProfile,
        transferQueue: { clearRestoredFlags: vi.fn() }, logResume: vi.fn(), fireRetryCallbacks,
        isLiveOnProfile: () => true, notify: { error: vi.fn() }, t: (key: string) => key };
    await new Function(...Object.keys(ctx), `${code}; return resumeOwnedEntries;`)(...Object.values(ctx))();
    expect(waitForLiveProfile.mock.calls).toEqual(expect.arrayContaining([['S', true], ['S', false]]));
    expect(fireRetryCallbacks.mock.calls).toEqual([[['plain'], 'S', false]]);
    expect(invoke).toHaveBeenCalledWith('provider_login_folder');
});

it('takes the overlay requirement of a resume connect from its caller', () => {
    expect(block('  const connectSavedProfileForResume =', '): Promise<boolean>')).toContain('requireOverlay: boolean');
    expect(app).toContain('await connectSavedProfileForResume(profile, false);');
});

// WebDAV with a files root found at connect: the binding names `/Vault`, a
// journal entry may hold either spelling of a path in it, and both are the one
// folder the backend owns. Unplaced, the window asked for no overlay and the
// backend refused every restored transfer into the folder.
const davRoot = '/remote.php/dav/files/alice';
const davPlace = async (path: string) => (path === davRoot || path.startsWith(`${davRoot}/`) ? path : `${davRoot}${path}`);
const murena = { id: 'M', name: 'M', username: 'alice', protocol: 'webdav', providerId: 'murena', initialPath: `${davRoot}/`, aeroCryptOverlay: { enabled: true, remoteScope: '/Vault' } };

it('retries a restored entry into the folder in either spelling with the overlay required', async () => {
    const code = (await transformWithOxc(block('  const retryRestoredEntry =', '  // Queues the restorable entries'), 'retry-spelling.ts')).code;
    const run = async (remotePath: string) => {
        const downloadFile = vi.fn(async (..._args: unknown[]) => true);
        const ctx = { useLatestCallback: (fn: unknown) => fn, unlockCount, unlocksSettled, queuedTargetGuard: () => () => {}, snapshotQueuedTarget: () => ({}), QueuedTargetChangedError: Error, syncCancelPendingRef: { current: null }, syncRunnerPendingRef: { current: null }, stopCountRef: { current: 0 }, transferQueue: { getItemNow: () => ({ status: 'pending' }), startTransfer: vi.fn(), failTransfer: vi.fn(), completeTransfer: vi.fn() },
            loadSavedServerProfiles: async () => [murena],
            restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: davPlace, restoredTransferLoginFolder: async () => null, isLiveOnProfile: () => true,
            invoke: vi.fn(async () => 31), downloadFile, uploadFile: vi.fn(), parentDir: () => '/local',
            batchCancelledRef: { current: false }, notify: { error: vi.fn(), errorToastOnly: vi.fn() }, toastError: vi.fn(), showToastNotifications: true, withoutErrorTag: (s: string) => s, t: (s: string) => s, humanLog: { logRaw: vi.fn() }, displayPathForRestore, formatTransferErrorReason, isCancelledTransferError: () => false };
        const retry = new Function(...Object.keys(ctx), `${code}; return retryRestoredEntry;`)(...Object.values(ctx));
        await retry('entry', { direction: 'download', profile_id: 'M', filename: 'x.bin', remote_path: remotePath, local_path: '/local/x.bin' });
        expect(ctx.transferQueue.failTransfer).not.toHaveBeenCalled();
        return downloadFile.mock.calls[0]?.[7];
    };
    const inside = { profileId: 'M', generation: 31, requireOverlay: true, cryptScope: `${davRoot}/Vault` };
    expect(await run('/Vault/x.bin')).toEqual(inside);
    expect(await run(`${davRoot}/Vault/x.bin`)).toEqual(inside);
    // Beside the folder, in either spelling, the entry needs no overlay.
    expect(await run('/Public/x.bin')).toEqual({ ...inside, requireOverlay: false });
    expect(await run(`${davRoot}/Public/x.bin`)).toEqual({ ...inside, requireOverlay: false });
});

it('resumes restored entries into the folder in either spelling behind the overlay', async () => {
    const code = (await transformWithOxc(block('      const resumeOwnedEntries =', '      if (isLiveOnProfile(profileId))'), 'resume-spelling.ts')).code;
    const fireRetryCallbacks = vi.fn();
    const waitForLiveProfile = vi.fn(async () => true);
    const ctx = { unlockCount, unlocksSettled, unlocks: unlockCount(), ended: false, groupIds: ['short', 'full', 'plain'], profileId: 'M', profile: murena,
        journalDescriptorsRef: { current: new Map([['short', { remote_path: '/Vault/a.bin' }], ['full', { remote_path: `${davRoot}/Vault/b.bin` }], ['plain', { remote_path: `${davRoot}/Public/c.txt` }]]) },
        restoredTransferCryptScope, restoredTransferRequiresOverlay, placeRemote: davPlace, restoredTransferLoginFolder: async () => null, waitForLiveProfile,
        transferQueue: { clearRestoredFlags: vi.fn() }, logResume: vi.fn(), fireRetryCallbacks };
    await new Function(...Object.keys(ctx), `${code}; return resumeOwnedEntries;`)(...Object.values(ctx))();
    // One callback per entry: both spellings wait for the overlay, the sibling does not.
    expect(fireRetryCallbacks.mock.calls).toEqual(expect.arrayContaining([[['short'], 'M', true], [['full'], 'M', true], [['plain'], 'M', false]]));
    expect(fireRetryCallbacks).toHaveBeenCalledTimes(3);
});
