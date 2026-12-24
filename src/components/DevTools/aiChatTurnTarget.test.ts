// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it, vi } from 'vitest';
import { createTurnTargets } from './aiChatTurnTarget';
import type { ChatInvoke } from './aiChatCancellableChat';
import { countUnlock, noteUnlock } from '../../utils/unlockCount';

/** A backend whose open target is `open.epoch`; `null` makes the read fail. */
function backend(epoch: number | null) {
    const open = { epoch, owner: '1:1' as string | null, holds: true };
    const invoke = vi.fn(async () => {
        if (open.epoch === null) throw new Error('STORE_NOT_READY');
        return { target: open.epoch, owner: open.owner, holds: open.holds };
    }) as unknown as ChatInvoke;
    return { open, targets: createTurnTargets(invoke) };
}

describe('the connection of a turn', () => {
    it('stays the one read at the send, whatever is opened afterwards', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.of('turn-1');
        open.epoch = 9;
        expect(await targets.of('turn-1')).toBe(4);
    });

    it('is not given to another turn, nor after the end', async () => {
        const { targets } = backend(4);
        targets.start('turn-1');
        expect(await targets.of('turn-0')).toBeUndefined();
        expect(await targets.of(null)).toBeUndefined();
        targets.end();
        expect(await targets.of('turn-1')).toBeUndefined();
    });

    it('is missing when it cannot be read', async () => {
        const { targets } = backend(null);
        targets.start('turn-1');
        expect(await targets.of('turn-1')).toBeUndefined();
    });

    it('is missing when an unlock overtook the read', async () => {
        const { targets } = backend(4);
        targets.start('turn-1');
        noteUnlock();
        expect(await targets.of('turn-1')).toBeUndefined();
    });

    it('waits for an unlock still running before it trusts the read', async () => {
        const { targets } = backend(4);
        let finish = () => {};
        const unlock = countUnlock(() => new Promise<void>(resolve => { finish = resolve; }));
        targets.start('turn-1');
        const target = targets.of('turn-1');
        await new Promise(resolve => setTimeout(resolve, 0));
        finish();
        await unlock;
        expect(await target).toBeUndefined();
    });
});

describe('whose connection the turn may be told of', () => {
    it('is the account that opened it, read with the target in one call', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        open.owner = '2:2';
        expect(await targets.ownerOf('turn-1')).toBe('1:1');
        expect(await targets.ownerOf('turn-0')).toBeUndefined();
        targets.end();
        expect(await targets.ownerOf('turn-1')).toBeUndefined();
    });

    it.each([
        ['another account opened it', { holds: false }],
        ['nobody is known to have opened it', { owner: null }],
    ])('is nobody when %s, and the target stays', async (_, change) => {
        const { open, targets } = backend(4);
        Object.assign(open, change);
        targets.start('turn-1');
        expect(await targets.ownerOf('turn-1')).toBeUndefined();
        expect(await targets.of('turn-1')).toBe(4);
    });

    it('is nobody when it cannot be read, or an unlock overtook the read', async () => {
        const unread = backend(null).targets;
        unread.start('turn-1');
        expect(await unread.ownerOf('turn-1')).toBeUndefined();
        const { targets } = backend(4);
        targets.start('turn-1');
        noteUnlock();
        expect(await targets.ownerOf('turn-1')).toBeUndefined();
    });
});

describe('a gui_run of the turn', () => {
    it('follows a navigation that moved the target and then failed', async () => {
        const { targets } = backend(4);
        targets.start('turn-1');
        const failed = async () => ({ ok: false, error: 'action_failed', gui_target: 6 });
        expect(await targets.followGuiRun('turn-1', failed)).toEqual({ ok: false, error: 'action_failed' });
        expect(await targets.of('turn-1')).toBe(6);
    });

    /** The page answers with the target the operation left open. */
    const leaves = (open: { epoch: number | null }, epoch: number) =>
        async () => { open.epoch = epoch; return { ok: true, gui_target: epoch }; };

    it.each(['connect', 'navigate'])('%s moves the turn to the target it answers', async (intent) => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', leaves(open, 5));
        expect(await targets.of('turn-1'), intent).toBe(5);
    });

    it('goes on with the target it answers, not with one opened right after', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', async () => { open.epoch = 9; return { ok: true, gui_target: 5 }; });
        expect(await targets.of('turn-1')).toBe(5);
    });

    it('without one in the answer the turn stays where it was', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.of('turn-1');
        for (const result of [{ ok: true }, { ok: false }, { ok: false, gui_target: '7' }, { ok: true, gui_target: -1 }, null, 'text']) {
            await targets.followGuiRun('turn-1', async () => { open.epoch = 7; return result; });
            expect(await targets.of('turn-1')).toBe(4);
        }
        await expect(targets.followGuiRun('turn-1', async () => { throw new Error('refused'); })).rejects.toThrow('refused');
        expect(await targets.of('turn-1')).toBe(4);
    });

    it('a turn without a connection does not find one by itself', async () => {
        const { open, targets } = backend(null);
        targets.start('turn-1');
        expect(await targets.of('turn-1')).toBeUndefined();
        await targets.followGuiRun('turn-1', async () => { open.epoch = 5; return { ok: true }; });
        expect(await targets.of('turn-1')).toBeUndefined();
    });

    it('the model does not see the target', async () => {
        const { targets } = backend(4);
        targets.start('turn-1');
        expect(await targets.followGuiRun('turn-1', async () => ({ ok: true, error: null, gui_target: 5 }))).toEqual({ ok: true, error: null });
        expect(await targets.followGuiRun(null, async () => ({ ok: true, gui_target: 5 }))).toEqual({ ok: true });
    });

    it('a turn ended meanwhile gets no connection back', async () => {
        const { targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', async () => { targets.end(); return { ok: true, gui_target: 5 }; });
        expect(await targets.of('turn-1')).toBeUndefined();
    });

    it('an unlock during the connect leaves the turn without a connection', async () => {
        const { targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', async () => { noteUnlock(); return { ok: true, gui_target: 5 }; });
        expect(await targets.of('turn-1')).toBeUndefined();
    });
});
