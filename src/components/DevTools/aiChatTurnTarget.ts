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
    start(turn: string): void;
    of(turn: string | null | undefined): Promise<number | undefined>;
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

const isTarget = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

export function createTurnTargets(invoke: ChatInvoke): TurnTargets {
    let current: string | null = null;
    let target: Promise<number | undefined> = Promise.resolve(undefined);
    let owner: Promise<string | undefined> = Promise.resolve(undefined);

    const read = async (): Promise<{ target?: number; owner?: string }> => {
        const unlocks = unlockCount();
        try {
            // Whose it is comes with the target: between two reads the
            // connection could become another account's.
            const open = await invoke<{ target: number; owner: string | null; holds: boolean }>('provider_gui_owner');
            // An unlock renews the target: what was asked before it must not
            // use the renewed one.
            await unlocksSettled();
            if (!isTarget(open.target) || unlockCount() !== unlocks) return {};
            return { target: open.target, owner: open.holds === true && open.owner ? open.owner : undefined };
        } catch {
            return {};
        }
    };

    return {
        start: (turn) => {
            current = turn;
            const open = read();
            target = open.then(answer => answer.target);
            owner = open.then(answer => answer.owner);
        },
        of: async (turn) => (turn && turn === current ? target : undefined),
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
        end: () => { current = null; target = Promise.resolve(undefined); owner = Promise.resolve(undefined); },
    };
}
