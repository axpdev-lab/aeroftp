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
     * Runs a `gui_run` of the turn. One that connects, or whose navigation
     * moves the target, answers with the one it left, and the turn goes on
     * there; after a disconnect it stays on the one that was closed. The
     * target is taken out of the result.
     */
    followGuiRun(turn: string | null | undefined, run: () => Promise<unknown>): Promise<unknown>;
    end(): void;
}

const isTarget = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

export function createTurnTargets(invoke: ChatInvoke): TurnTargets {
    let current: string | null = null;
    let target: Promise<number | undefined> = Promise.resolve(undefined);

    const read = async (): Promise<number | undefined> => {
        const unlocks = unlockCount();
        try {
            const epoch = await invoke<number>('provider_gui_target_epoch');
            // An unlock renews the target: what was asked before it must not
            // use the renewed one.
            await unlocksSettled();
            return isTarget(epoch) && unlockCount() === unlocks ? epoch : undefined;
        } catch {
            return undefined;
        }
    };

    return {
        start: (turn) => { current = turn; target = read(); },
        of: async (turn) => (turn && turn === current ? target : undefined),
        followGuiRun: async (turn, run) => {
            const unlocks = unlockCount();
            const result = await run();
            if (!result || typeof result !== 'object' || !('gui_target' in result)) return result;
            const { gui_target: left, ...answer } = result as { ok?: unknown; gui_target: unknown };
            await unlocksSettled();
            if (answer.ok === true && isTarget(left) && turn && turn === current) {
                target = Promise.resolve(unlockCount() === unlocks ? left : undefined);
            }
            return answer;
        },
        end: () => { current = null; target = Promise.resolve(undefined); },
    };
}
