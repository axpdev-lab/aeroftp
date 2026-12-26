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

const SIGN_IN_REFUSED = [
    /(?:authentication|log-?in|sign-?in) (?:failed|incorrect|rejected|refused)|AuthenticationFailed/i,
    // The codes of HTTP, FTP and SMTP for it, where a code stands: `a.ts:401:7` is a line.
    /\[(?:401|530|535)\]|(?:^|:\s+|\()(?:401|530|535)(?=$|[\s:)-])/,
    /\b(?:status|code|error|https?(?:\/[\d.]+)?)[\s:=]+(?:401|530|535)\b/i,
];

/** Whether a server refused the sign-in. Its own words can then repeat the password
 *  (`530 Login incorrect: hunter2`), where no pattern can tell it from the rest. */
export const signInRefused = (reason: string): boolean => SIGN_IN_REFUSED.some(pattern => pattern.test(reason));

/** An error text as the chat and the model may read it: without the credentials a
 *  pattern can find, and with none of the server's words when it refused the sign-in. */
export const safeToolError = (reason: string): string => (signInRefused(reason)
    ? 'The server refused the sign-in. Check the user name and the password or key saved for it.'
    : redactCredentials(reason));

/** The outcome of a call that did not complete: the model gets the reason,
 *  without the credentials an error text can carry. */
export function toolFailed(reason: string): ToolOutcome {
    return { content: `Error: ${safeToolError(reason)}`, status: 'failed' };
}

/** Thrown when the user answers no in the approval window. */
export class ToolDeniedError extends Error {}

/** An MCP call that did not complete: the message is in the language of the app. */
export class McpToolError extends Error {
    constructor(message: string, readonly code: string) { super(message); }
}

/** Whether the app stopped waiting for a tool because its turn ended: the text of
 *  `ai_core::tools::CANCELLED`, or the code of a cancelled MCP call. It says nothing
 *  of the tool: a step under way, or another server, can go on to the end. */
export const stoppedWaiting = (error: unknown): boolean =>
    /Tool cancelled: the turn was stopped|\bMCP_TOOL_CANCELLED\b/.test(error instanceof McpToolError ? error.code : toolErrorText(error));

export const TOOL_CANCELLED: ToolOutcome = { content: 'Error: execution cancelled', status: 'cancelled' };
export const TOOL_TARGET_CHANGED: ToolOutcome = {
    content: 'Error: the connection or the account changed during this turn, so the turn ended.', status: 'target_changed',
};
export const TOOL_DENIED: ToolOutcome = {
    content: 'The user denied this tool call. Do not try it again unless the user asks for it.', status: 'denied',
};

/** False when the tool gave no result of its own, whatever stopped it. */
export const toolRan = (outcome: ToolOutcome): boolean => outcome.status === 'ok' || outcome.status === 'reported';

/** Whether the tool's own result reports a failure: `success: false`, the `isError`
 *  of an MCP server, or a batch that could not do some of its items. The words in a
 *  result say nothing here: a listing with `error.log` in it is a good one. A
 *  failure count above zero or a non-empty `abandoned_error` is a failure. */
export function resultReportsFailure(result: unknown): boolean {
    if (!result || typeof result !== 'object') return false;
    const r = result as Record<string, unknown>;
    if (('success' in r && !r.success) || r.isError === true || r.status === 'partial') return true;
    if (typeof r.abandoned_error === 'string' && r.abandoned_error.length > 0) return true;
    const summary = (r.summary && typeof r.summary === 'object' ? r.summary : {}) as Record<string, unknown>;
    const some = (count: unknown) => typeof count === 'number' && count > 0;
    if ([summary.errors, summary.failed_files, r.delete_errors, r.scan_errors, r.action_errors, r.hash_errors, r.abandoned_cancel_errors].some(some)) return true;
    const batch = ['failed', 'uploaded', 'downloaded'].some(key => typeof r[key] === 'number');
    return batch && Array.isArray(r.errors) && r.errors.length > 0;
}

/** Whether a step counts for the circuit breaker: only a tool that failed. What the
 *  user denied, a stop and a changed connection are not errors of the run. */
export const stepFailed = (outcomes: ToolOutcome[]): boolean =>
    outcomes.some(outcome => outcome.status === 'failed' || outcome.status === 'reported');

/** The results of one step as the single text a model without tool messages reads. */
export function joinToolOutcomes(outcomes: ToolOutcome[]): string {
    return outcomes.map(outcome => outcome.content).filter(Boolean).join('\n---\n');
}
