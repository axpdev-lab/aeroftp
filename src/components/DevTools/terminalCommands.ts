// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { SavedProfileTarget } from '../../types';

export interface TerminalRequest {
    command: string;
    /** Only a note about a command that already ran: nothing is executed. */
    displayOnly?: boolean;
    /** Typed at the prompt, for the user to confirm with Enter. */
    insertOnly?: boolean;
    /** The command names a file of this machine: never for an SSH tab. */
    local?: boolean;
}

/** Sent when a command did not run, or may not have. Neither this nor a notice
 *  repeats the command: it can hold a password or a token. */
export const COMMAND_NOT_SENT = 'terminal-command-not-sent';

export interface CommandFailure {
    /** The terminal in view says it itself. */
    shown: boolean;
    /** The write failed, so part of the command may have arrived. */
    unconfirmed?: boolean;
    /** The prompt holds text the user has not submitted. */
    lineNotEmpty?: boolean;
}

export function announceCommandFailure(detail: CommandFailure): void {
    window.dispatchEvent(new CustomEvent<CommandFailure>(COMMAND_NOT_SENT, { detail }));
}

/** How long a command waits for the Terminal column to open. A column with no
 *  room never opens, and a command must not run by surprise much later. */
export const TERMINAL_OPEN_LIMIT_MS = 3000;

/** The login a shell was asked for. */
export interface ShellTarget {
    host: string;
    port: number;
    username: string;
    privateKeyPath?: string;
    /** The saved profile whose password Rust reads, when the page has none. */
    savedProfileId?: string;
    /** Where that profile pointed when the session connected. */
    profileTarget?: SavedProfileTarget;
}

let openShell: ((target: ShellTarget) => void) | null = null;
let shellAsked: { target: ShellTarget; expiry: number } | null = null;

/** Open the SSH shell of `target`, the connected server, now or as the column
 *  opens. The column may open on another server: the receiver must compare. A
 *  request that found no column is dropped, and the user is told. */
export function requestSshShell(target: ShellTarget): void {
    if (openShell) {
        openShell(target);
        return;
    }
    if (shellAsked) window.clearTimeout(shellAsked.expiry);
    const expiry = window.setTimeout(() => {
        shellAsked = null;
        announceCommandFailure({ shown: false });
    }, TERMINAL_OPEN_LIMIT_MS);
    shellAsked = { target, expiry };
}

/** Receive the requests, one already waiting first. Returns the way to stop. */
export function receiveSshShellRequests(next: (target: ShellTarget) => void): () => void {
    openShell = next;
    const waiting = shellAsked;
    shellAsked = null;
    if (waiting) {
        window.clearTimeout(waiting.expiry);
        next(waiting.target);
    }
    return () => {
        if (openShell === next) openShell = null;
    };
}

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
            announceCommandFailure({ shown: false });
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
