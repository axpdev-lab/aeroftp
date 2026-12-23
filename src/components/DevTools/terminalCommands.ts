// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

export interface TerminalRequest {
    command: string;
    /** Only a note about a command that already ran: nothing is executed. */
    displayOnly?: boolean;
    /** Typed at the prompt, for the user to confirm with Enter. */
    insertOnly?: boolean;
    /** The command names a file of this machine: never for an SSH tab. */
    local?: boolean;
}

/** Sent when a command went nowhere. `detail.command` is set when no terminal
 *  was there to say so itself. */
export const COMMAND_NOT_SENT = 'terminal-command-not-sent';

/** How long a command waits for the Terminal column to open. A column with no
 *  room never opens, and a command must not run by surprise much later. */
export const TERMINAL_OPEN_LIMIT_MS = 3000;

type Receiver = (request: TerminalRequest) => void;

let receiver: Receiver | null = null;
let waiting: Array<{ request: TerminalRequest; expiry: number }> = [];

/**
 * Hand a command to the terminal. The Terminal column mounts only while it is
 * shown, so a command sent as the column opens waits for it.
 */
export function sendTerminalCommand(request: TerminalRequest): void {
    if (!request.command) return;
    if (receiver) {
        receiver(request);
        return;
    }
    // A note has no terminal to be shown in.
    if (request.displayOnly) return;
    const entry = {
        request,
        expiry: window.setTimeout(() => {
            waiting = waiting.filter(other => other !== entry);
            window.dispatchEvent(new CustomEvent(COMMAND_NOT_SENT, { detail: { command: request.command } }));
        }, TERMINAL_OPEN_LIMIT_MS),
    };
    waiting.push(entry);
}

/** Receive the commands, those already waiting first. Returns the way to stop. */
export function receiveTerminalCommands(next: Receiver): () => void {
    receiver = next;
    const due = waiting;
    waiting = [];
    due.forEach(({ request, expiry }) => {
        window.clearTimeout(expiry);
        next(request);
    });
    return () => {
        if (receiver === next) receiver = null;
    };
}
