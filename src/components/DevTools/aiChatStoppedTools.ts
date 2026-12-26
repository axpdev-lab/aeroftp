// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { StoppedTool } from '../../utils/chatHistory';
import type { Message } from './aiChatTypes';
import { getToolLabel } from './aiChatToolLabels';

type Translate = (key: string, params?: Record<string, string | number>) => string;
type Outcome = Exclude<StoppedTool['outcome'], 'unknown'>;

/** One call, from before it is asked for until the chat has what came of it. */
export interface ToolRun {
    /** The backend is asked to run it: from here on, ending the turn does not undo it. */
    started(): void;
    /** What came of it. Nothing for a call that never started. */
    ended(outcome: Outcome): void;
    /** The chat has its result, or nobody waits for it any more. */
    close(): void;
}

/**
 * The calls under way. Ending a turn does not interrupt a tool that has started:
 * it goes on, and its result has no turn to go to. `leave` says which ones those
 * are, and `late` is called for each that ends afterwards.
 */
export function createToolRuns(late: (id: string, outcome: Outcome) => void) {
    interface Entry { id: string; name: string; turn: string | undefined; started: boolean; outcome: StoppedTool['outcome']; left: boolean }
    const entries = new Set<Entry>();
    return {
        open(name: string, turn: string | undefined): ToolRun {
            const entry: Entry = { id: crypto.randomUUID(), name, turn, started: false, outcome: 'unknown', left: false };
            entries.add(entry);
            return {
                started: () => { entry.started = true; entry.outcome = 'unknown'; },
                ended: outcome => {
                    if (entry.outcome === outcome) return;
                    entry.outcome = outcome;
                    if (entry.left) late(entry.id, outcome);
                },
                close: () => { entries.delete(entry); },
            };
        },
        /** The tools of `turn`, which ends now, that had started and whose result the chat does not have. */
        leave(turn: string | null): StoppedTool[] {
            const left = [...entries].filter(entry => entry.started && !entry.left && entry.turn === turn);
            for (const entry of left) entry.left = true;
            return left.map(({ id, name, outcome }) => ({ id, name, outcome }));
        },
    };
}

const describe = (tools: StoppedTool[], t: Translate): string =>
    tools.map(tool => t(`ai.stoppedTool.${tool.outcome}`, { tool: getToolLabel(tool.name, t) })).join('\n\n');

/** What the chat shows for them. */
export const stoppedToolsMessage = (stoppedTools: StoppedTool[], t: Translate): Message => ({
    id: crypto.randomUUID(),
    role: 'assistant',
    content: describe(stoppedTools, t),
    stoppedTools,
    timestamp: new Date(),
});

/** `messages` with what came of the call `id`, wherever a message names it: a branch
 *  holds a copy. The same list when none does, as when another chat is open. */
export function withLateOutcome(messages: Message[], id: string, outcome: Outcome, t: Translate): Message[] {
    if (!messages.some(message => message.stoppedTools?.some(tool => tool.id === id))) return messages;
    return messages.map(message => {
        if (!message.stoppedTools?.some(tool => tool.id === id)) return message;
        const stoppedTools = message.stoppedTools.map(tool => (tool.id === id ? { ...tool, outcome } : tool));
        return { ...message, stoppedTools, content: describe(stoppedTools, t) };
    });
}

/** What came of calls after their turn, for the time the app runs: the chat that
 *  names one can be closed when it ends, or a branch of it, or the whole panel. */
const lateOutcomes = new Map<string, Outcome>();
export const keepLateOutcome = (id: string, outcome: Outcome): void => { lateOutcomes.set(id, outcome); };

/** `messages` with every end that came while they were not on screen. */
export const withKeptOutcomes = (messages: Message[], t: Translate): Message[] =>
    [...lateOutcomes].reduce((list, [id, outcome]) => (
        list.some(message => message.stoppedTools?.some(tool => tool.id === id && tool.outcome !== outcome))
            ? withLateOutcome(list, id, outcome, t) : list), messages);
