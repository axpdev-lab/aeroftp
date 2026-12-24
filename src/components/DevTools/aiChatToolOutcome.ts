// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { redactCredentials } from '../../utils/redactSensitive';

/**
 * How one tool call ended, next to the text the model receives.
 * - `ok`: the tool ran and reported no failure.
 * - `reported`: the tool ran, and its own result says that it failed.
 * - `failed`: the call threw, was refused by a check, or never ran.
 * - `denied`: the user did not approve it. Trying again is not a fix.
 * - `cancelled`: the turn it belonged to was stopped.
 * - `target_changed`: the connection or the account changed, which ends the turn.
 */
export interface ToolOutcome {
    content: string;
    status: 'ok' | 'reported' | 'failed' | 'denied' | 'cancelled' | 'target_changed';
}

/** The text of anything a tool call can throw: a backend rejection is a plain
 *  string, a frontend one an Error, a structured one an object. */
export function toolErrorText(error: unknown): string {
    if (typeof error === 'string') return error;
    if (error && typeof error === 'object') {
        const { message } = error as { message?: unknown };
        if (typeof message === 'string' && message) return message;
        if (error instanceof Error) return String(error);
        try { return JSON.stringify(error); } catch { return String(error); }
    }
    return String(error);
}

/** The outcome of a call that did not complete: the model gets the reason,
 *  without the credentials an error text can carry. */
export function toolFailed(reason: string): ToolOutcome {
    return { content: `Error: ${redactCredentials(reason)}`, status: 'failed' };
}

/** Thrown when the user answers no in the approval window. */
export class ToolDeniedError extends Error {}

export const TOOL_CANCELLED: ToolOutcome = { content: 'Error: execution cancelled', status: 'cancelled' };
export const TOOL_TARGET_CHANGED: ToolOutcome = {
    content: 'Error: the connection or the account changed during this turn, so the turn ended.', status: 'target_changed',
};
export const TOOL_DENIED: ToolOutcome = {
    content: 'The user denied this tool call. Do not try it again unless the user asks for it.', status: 'denied',
};

/** False when the tool gave no result of its own, whatever stopped it. */
export const toolRan = (outcome: ToolOutcome): boolean => outcome.status === 'ok' || outcome.status === 'reported';

/** The results of one step as the single text a model without tool messages reads. */
export function joinToolOutcomes(outcomes: ToolOutcome[]): string {
    return outcomes.map(outcome => outcome.content).filter(Boolean).join('\n---\n');
}
