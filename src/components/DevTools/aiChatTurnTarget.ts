// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { unlockCount, unlocksSettled } from '../../utils/unlockCount';
import type { ChatInvoke } from './aiChatCancellableChat';

/** The `gui_run` intents that can leave another target open. */
const MOVING_INTENTS = new Set<unknown>(['connect', 'disconnect', 'navigate']);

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
     * Runs a `gui_run` of the turn. One that connects, disconnects or opens
     * another folder moves the turn to what it left open.
     */
    followGuiRun<T>(turn: string | null | undefined, intent: unknown, run: () => Promise<T>): Promise<T>;
    end(): void;
}

export function createTurnTargets(invoke: ChatInvoke): TurnTargets {
    let current: string | null = null;
    let target: Promise<number | undefined> = Promise.resolve(undefined);

    const read = async (unlocks = unlockCount()): Promise<number | undefined> => {
        try {
            const epoch = await invoke<number>('provider_gui_target_epoch');
            // An unlock renews the target: what was asked before it must not
            // use the renewed one.
            await unlocksSettled();
            return Number.isSafeInteger(epoch) && epoch >= 0 && unlockCount() === unlocks ? epoch : undefined;
        } catch {
            return undefined;
        }
    };

    return {
        start: (turn) => { current = turn; target = read(); },
        of: async (turn) => (turn && turn === current ? target : undefined),
        followGuiRun: async (turn, intent, run) => {
            if (!turn || turn !== current || !MOVING_INTENTS.has(intent)) return run();
            const unlocks = unlockCount();
            // Opening a folder keeps the connection: if the user has switched
            // it since, the turn does not follow them there.
            const follows = intent !== 'navigate' || await read() === await target;
            const result = await run();
            const failed = (result as { success?: unknown } | null | undefined)?.success === false;
            if (follows && !failed && turn === current) target = read(unlocks);
            return result;
        },
        end: () => { current = null; target = Promise.resolve(undefined); },
    };
}
