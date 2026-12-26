// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { unlockCount, unlocksSettled } from '../../utils/unlockCount';
import type { ChatInvoke } from './aiChatCancellableChat';

/**
 * The connection each turn works on.
 *
 * It is read when the message is sent and goes with every tool call, so a
 * turn cannot carry on with what the user, or another account, opened in the
 * meantime. Without a value (the read failed, or an unlock overtook it) the
 * backend refuses the tools that use the open connection and runs the others.
 */
export interface TurnTargets {
    /**
     * `held` is what a plan was reviewed for (`held()` of the turn that made
     * it): running it is a turn on that connection and account, whatever is
     * open by then.
     */
    start(turn: string, held?: HeldTurn): void;
    of(turn: string | null | undefined): Promise<number | undefined>;
    /** The account in use when the turn started, for the saved servers. */
    accountOf(turn: string | null | undefined): Promise<string | undefined>;
    held(turn: string | null | undefined): Promise<HeldTurn>;
    /**
     * The account the open connection belonged to when the turn read its
     * target, if it was the one in use: only then may the text sent to the
     * model say what is on that connection. `undefined` when it is another
     * account's, nobody's, or could not be read.
     */
    ownerOf(turn: string | null | undefined): Promise<string | undefined>;
    /**
     * Runs a `gui_run` of the turn. One that connects, or whose navigation
     * moves the target, answers with the one it left, and the turn goes on
     * there, also when the navigation then failed; after a disconnect it
     * stays on the one that was closed. The target is taken out of the result.
     */
    followGuiRun(turn: string | null | undefined, run: () => Promise<unknown>): Promise<unknown>;
    end(): void;
}

/** The preview an approval shows: `preview_edit` with these arguments. */
export type PreviewEdit = (args: Record<string, unknown>) => Promise<unknown>;

export interface HeldTurn { target?: number; account?: string }

/**
 * What each transfer plan on screen was reviewed for, by its message. Kept out
 * of the message, as a chat is saved and these values are this run's of the
 * app: a plan of a chat saved before has none, and reaches no open connection.
 * One for the window, for the reason `accountHistory` is.
 */
export const reviewedPlans = new Map<string, HeldTurn>();

/**
 * Which messages of the chat go to the model again. What was said under one
 * account stays on screen, and is not sent under the next one: neither what it
 * asked nor what the tools answered it. One for the window, as the panel can
 * be closed and opened again between two messages.
 */
export function createAccountHistory() {
    // The account of the last message sent: undefined in it when none could be
    // read yet, no value while nothing was sent.
    let last: { account: string | undefined } | undefined;
    let before: Promise<unknown> = Promise.resolve();
    // Under whom each message was said. It is known from the next one sent, or
    // when its chat leaves the screen: it can come back under another account.
    const saidUnder = new Map<string, string | undefined>();
    const withheld = new Set<string>();
    const note = (messages: readonly { id: string }[]) => {
        if (last) for (const { id } of messages) if (!saidUnder.has(id)) saidUnder.set(id, last.account);
    };
    const classify = <T extends { id: string }>(messages: readonly T[], account: string | undefined): T[] => {
        note(messages);
        if (last) for (const { id } of messages) if (account === undefined || saidUnder.get(id) !== account) withheld.add(id);
        if (account !== undefined || !last) last = { account };
        note(messages);
        return messages.filter(({ id }) => !withheld.has(id));
    };
    return {
        /**
         * Called once for each message, when it is sent and with the chat
         * before it: one that then fails, or is stopped, stays on screen and
         * was said under its account all the same. The messages are taken in
         * the order they were sent, however late their account is read.
         */
        of<T extends { id: string }>(messages: readonly T[], account: Promise<string | undefined>): Promise<T[]> {
            const own = before.then(() => account).catch(() => undefined).then(read => classify(messages, read));
            before = own;
            return own;
        },
        /** `to` is a copy of the message `from`, as a branch makes: said under the same account. */
        copied(from: string, to: string): void {
            before = before.then(() => {
                note([{ id: from }]);
                if (saidUnder.has(from)) saidUnder.set(to, saidUnder.get(from));
                if (withheld.has(from)) withheld.add(to);
            });
        },
        /** Another chat, or another branch, takes the place of `messages` on screen. */
        left(messages: readonly { id: string }[]): void {
            before = before.then(() => note(messages));
        },
    };
}
export const accountHistory = createAccountHistory();

const isTarget = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

export function createTurnTargets(invoke: ChatInvoke): TurnTargets {
    let current: string | null = null;
    let target: Promise<number | undefined> = Promise.resolve(undefined);
    let owner: Promise<string | undefined> = Promise.resolve(undefined);
    let account: Promise<string | undefined> = Promise.resolve(undefined);

    const read = async (): Promise<{ target?: number; owner?: string; account?: string }> => {
        const unlocks = unlockCount();
        try {
            // Whose it is comes with the target: between two reads the
            // connection could become another account's.
            const open = await invoke<{ target: number; owner: string | null; holds: boolean; account: string | null }>('provider_gui_owner');
            // An unlock renews the target: what was asked before it must not
            // use the renewed one.
            await unlocksSettled();
            const account = open.account || undefined;
            if (!isTarget(open.target) || unlockCount() !== unlocks) return { account };
            return { target: open.target, account, owner: open.holds === true && open.owner ? open.owner : undefined };
        } catch {
            return {};
        }
    };

    return {
        start: (turn, held) => {
            current = turn;
            const open = held ? Promise.resolve({ ...held, owner: undefined }) : read();
            target = open.then(answer => answer.target);
            owner = open.then(answer => answer.owner);
            account = open.then(answer => answer.account);
        },
        of: async (turn) => (turn && turn === current ? target : undefined),
        accountOf: async (turn) => (turn && turn === current ? account : undefined),
        held: async (turn) => {
            if (!turn || turn !== current) return {};
            const [reviewed, under] = [target, account];
            return { target: await reviewed, account: await under };
        },
        ownerOf: async (turn) => (turn && turn === current ? owner : undefined),
        followGuiRun: async (turn, run) => {
            const unlocks = unlockCount();
            const result = await run();
            if (!result || typeof result !== 'object' || !('gui_target' in result)) return result;
            const { gui_target: left, ...answer } = result as { gui_target: unknown };
            await unlocksSettled();
            if (isTarget(left) && turn && turn === current) {
                target = Promise.resolve(unlockCount() === unlocks ? left : undefined);
            }
            return answer;
        },
        end: () => { current = null; target = Promise.resolve(undefined); owner = Promise.resolve(undefined); account = Promise.resolve(undefined); },
    };
}
