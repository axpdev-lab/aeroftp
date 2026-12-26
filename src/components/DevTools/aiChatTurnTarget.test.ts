// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it, vi } from 'vitest';
import { createAccountHistory, createTurnTargets } from './aiChatTurnTarget';
import type { ChatInvoke } from './aiChatCancellableChat';
import { countUnlock, noteUnlock } from '../../utils/unlockCount';

/** A backend whose open target is `open.epoch`; `null` makes the read fail. */
function backend(epoch: number | null) {
    const open = { epoch, owner: '1:1' as string | null, holds: true, account: '1:1' as string | null };
    const invoke = vi.fn(async () => {
        if (open.epoch === null) throw new Error('STORE_NOT_READY');
        return { target: open.epoch, owner: open.owner, holds: open.holds, account: open.account };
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

describe('the account of a turn', () => {
    it('is the one in use at the send, for that turn alone', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        open.account = '2:2';
        expect(await targets.accountOf('turn-1')).toBe('1:1');
        expect(await targets.accountOf('turn-0')).toBeUndefined();
        targets.end();
        expect(await targets.accountOf('turn-1')).toBeUndefined();
    });

    it('stays when another account holds the connection, or an unlock overtook the read', async () => {
        const { open, targets } = backend(4);
        Object.assign(open, { owner: '2:2', holds: false });
        targets.start('turn-1');
        noteUnlock();
        expect(await targets.accountOf('turn-1')).toBe('1:1');
        expect(await targets.of('turn-1')).toBeUndefined();
    });
});

describe('a plan reviewed in a turn', () => {
    it('runs as a turn on that connection and account', async () => {
        const { open, targets } = backend(4);
        targets.start('turn-1');
        const reviewed = await targets.held('turn-1');
        expect(reviewed).toEqual({ target: 4, account: '1:1' });
        Object.assign(open, { epoch: 9, account: '2:2' });
        targets.start('plan', reviewed);
        expect(await targets.of('plan')).toBe(4);
        expect(await targets.accountOf('plan')).toBe('1:1');
        // Not told of it: nothing of a plan is written to the model.
        expect(await targets.ownerOf('plan')).toBeUndefined();
        expect(await targets.held('turn-1')).toEqual({});
    });

    it('without what it was reviewed for is on nothing, not on what is open', async () => {
        const { targets } = backend(4);
        targets.start('plan', {});
        expect(await targets.of('plan')).toBeUndefined();
        expect(await targets.accountOf('plan')).toBeUndefined();
    });
});

describe('what of the chat goes to the model again', () => {
    const chat = (text: string) => [...text].map(id => ({ id }));
    const start = () => {
        const history = createAccountHistory();
        return async (text: string, account: string | undefined | Promise<string | undefined>) =>
            (await history.of(chat(text), Promise.resolve(account))).map(message => message.id).join('');
    };

    it('is what was said under the account in use since it is', async () => {
        const sent = start();
        expect(await sent('ab', '1:1')).toBe('ab');
        expect(await sent('abc', '1:1')).toBe('abc');
        expect(await sent('abcd', '2:2')).toBe('');
        expect(await sent('abcdef', '2:2')).toBe('ef');
        // Back to the first one: it does not hear the second.
        expect(await sent('abcdefg', '1:3')).toBe('');
    });

    it('is nothing while the account cannot be read', async () => {
        const sent = start();
        await sent('a', '1:1');
        expect(await sent('ab', undefined)).toBe('');
        expect(await sent('abc', '1:1')).toBe('c');
    });

    it('is nothing of what was said before any account could be read', async () => {
        const sent = start();
        await sent('', undefined);
        expect(await sent('a', '2:2')).toBe('');
        expect(await sent('ab', '2:2')).toBe('b');
    });

    it.each([
        ['in the branch', 'xyz'],
        ['in the chat the branch was made from', 'abc'],
        ['in the chat closed since', 'pq'],
    ])('is nothing of what the account before said %s, opened again', async (_, opened) => {
        const history = createAccountHistory();
        const send = async (text: string, account: string) =>
            (await history.of(chat(text), Promise.resolve(account))).map(({ id }) => id).join('');
        await send('p', '1:1');
        history.left(chat('pq'));
        await send('a', '1:1');
        history.copied('a', 'x');
        history.copied('b', 'y');
        history.left(chat('abc'));
        await send('xy', '1:1');
        history.left(chat('xyz'));
        expect(await send('n', '2:2')).toBe('');
        expect(await send(opened, '2:2')).toBe('');
        // What the second one says there goes on.
        expect(await send(`${opened}w`, '2:2')).toBe('w');
    });

    it('is nothing of a copy whose source is withheld after it was made', async () => {
        const history = createAccountHistory();
        const send = async (text: string, account: string) =>
            (await history.of(chat(text), Promise.resolve(account))).map(({ id }) => id).join('');
        await send('a', '1:1');
        history.copied('a', 'x');
        expect(await send('a', '2:2')).toBe('');
        expect(await send('x', '2:2')).toBe('');
    });

    it('is nothing of the copies made under another account than the one they were said under', async () => {
        const history = createAccountHistory();
        const send = async (text: string, account: string) =>
            (await history.of(chat(text), Promise.resolve(account))).map(({ id }) => id).join('');
        await send('', '1:1');
        history.left(chat('ab'));
        await send('', '2:2');
        history.copied('a', 'x');
        expect(await send('x', '2:2')).toBe('');
    });

    it('goes by the order the messages were sent in, however late an account is read', async () => {
        const sent = start();
        let read = (_: string) => {};
        const first = sent('', new Promise<string>(resolve => { read = resolve; }));
        const second = sent('a', '2:2');
        read('1:1');
        expect(await first).toBe('');
        expect(await second).toBe('');
        expect(await sent('ab', '2:2')).toBe('b');
    });

    it('takes a copy of a message for what the message is, also while an account is being read', async () => {
        const history = createAccountHistory();
        const under = async (text: string, account: string | Promise<string>) => (await history.of(chat(text), Promise.resolve(account))).map(({ id }) => id).join('');
        await under('a', '1:1');
        let read = (_: string) => {};
        const next = under('a', new Promise<string>(resolve => { read = resolve; }));
        history.copied('a', 'x');
        history.copied('b', 'y');
        read('2:2');
        expect(await next).toBe('');
        expect(await under('xy', '2:2')).toBe('y');
    });

    it('goes on after an account whose read failed', async () => {
        const history = createAccountHistory();
        expect(await history.of(chat(''), Promise.reject(new Error('STORE_NOT_READY')))).toEqual([]);
        expect(await history.of(chat('a'), Promise.resolve('1:1'))).toEqual([]);
    });
});
