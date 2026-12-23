// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it, vi } from 'vitest';
import { createTurnTargets } from './aiChatTurnTarget';
import type { ChatInvoke } from './aiChatCancellableChat';
import { countUnlock, noteUnlock } from '../../utils/unlockCount';

/** A backend whose open target is `open.epoch`; `null` makes the read fail. */
function backend(epoch: number | null) {
    const open = { epoch };
    const invoke = vi.fn(async () => {
        if (open.epoch === null) throw new Error('STORE_NOT_READY');
        return open.epoch;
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

describe('a gui_run of the turn', () => {
    const opens = (open: { epoch: number | null }, epoch: number, result: unknown = { success: true }) =>
        async () => { open.epoch = epoch; return result; };

    it.each(['connect', 'disconnect', 'navigate'])('%s moves the turn to what it left open', async (intent) => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', intent, opens(open, 5));
        expect(await targets.of('turn-1')).toBe(5);
    });

    it('any other intent leaves the turn where it was', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.of('turn-1');
        await targets.followGuiRun('turn-1', 'refresh', opens(open, 5));
        expect(await targets.of('turn-1')).toBe(4);
    });

    it('navigate does not follow the user to a connection opened meanwhile', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.of('turn-1');
        open.epoch = 7;
        await targets.followGuiRun('turn-1', 'navigate', async () => ({ success: true }));
        expect(await targets.of('turn-1')).toBe(4);
    });

    it('a connect that failed moves nothing', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.of('turn-1');
        await targets.followGuiRun('turn-1', 'connect', opens(open, 5, { success: false }));
        expect(await targets.of('turn-1')).toBe(4);
        await expect(targets.followGuiRun('turn-1', 'connect', async () => { throw new Error('refused'); })).rejects.toThrow('refused');
        expect(await targets.of('turn-1')).toBe(4);
    });

    it('a turn ended meanwhile gets no connection back', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', 'connect', async () => { targets.end(); open.epoch = 5; });
        expect(await targets.of('turn-1')).toBeUndefined();
    });

    it('an unlock during the connect leaves the turn without a connection', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        await targets.followGuiRun('turn-1', 'connect', async () => { noteUnlock(); open.epoch = 5; });
        expect(await targets.of('turn-1')).toBeUndefined();
    });
});
