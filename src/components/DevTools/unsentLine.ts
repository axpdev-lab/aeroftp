// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { IMarker, Terminal } from '@xterm/xterm';

// What xterm sends on its own, through the same event as the keys: cursor
// position, device attributes and status, mode and focus reports, colors.
// eslint-disable-next-line no-control-regex
export const TERMINAL_REPLIES = /^(?:\x1b\[(?:[?>]?[\d;]*(?:[Rcn]|\$y)|[IO])|\x1b\]\d[^\x07\x1b]*(?:\x07|\x1b\\)|\x1bP[^\x1b]*\x1b\\)+$/;

// eslint-disable-next-line no-control-regex
const CONTROL = /[\x00-\x1f\x7f-\x9f]/;
// eslint-disable-next-line no-control-regex
const BRACKETED_PASTE = /^\x1b\[200~([\s\S]*?)(?:\x1b\[201~)?$/;
// Ctrl+A, D, K, L, U and W leave an empty line empty.
const HARMLESS_WHEN_EMPTY = '\x01\x04\x0b\x0c\x15\x17';

interface Line {
    /** Characters typed and not erased. */
    typed: number;
    /** A key whose effect only the shell knows: history, completion, search. */
    edited: boolean;
    /** Enter came after such a key. It may only have picked an entry of a menu,
     *  as in the history search of fzf, so the screen has to confirm it. */
    entered: boolean;
    /** Where the cursor was before the first key. The marker follows the row as
     *  the screen scrolls; the alternate screen has none. */
    x: number;
    y: number;
    marker?: IMarker;
}

/**
 * Whether the user has text at the prompt that was not submitted. No shell
 * says so, and a remote one cannot be asked, so it comes from what was typed
 * and from where the cursor is. In doubt the line counts as not empty: refusing
 * a command costs an Enter, joining it to `rm -rf build/` costs files.
 *
 * Not seen: the continuation of a command over more lines, whose first line
 * was submitted.
 */
export class UnsentLine {
    private lines: { normal?: Line; alternate?: Line } = {};

    constructor(private readonly term: Pick<Terminal, 'buffer' | 'registerMarker'>) {}

    /** Everything that reaches the shell without being a command of the app. */
    input(data: string): void {
        if (TERMINAL_REPLIES.test(data)) return;
        this.settle();
        const pasted = BRACKETED_PASTE.exec(data)?.[1];
        if (pasted !== undefined) {
            // Taken as it is: its line breaks submit nothing.
            if (pasted) this.type([...pasted].length);
        } else if (data.startsWith('\x1b')) {
            // Alt+Enter too, which adds a line in some shells.
            this.edit();
        } else {
            for (const key of data) this.key(key);
        }
    }

    isEmpty(): boolean {
        this.settle();
        return !this.line;
    }

    /** A new shell starts at an empty prompt. */
    reset(): void {
        this.lines.normal?.marker?.dispose();
        this.lines = {};
    }

    private get screen(): 'normal' | 'alternate' {
        return this.term.buffer.active.type;
    }

    private get line(): Line | undefined {
        return this.lines[this.screen];
    }

    private clear(): void {
        this.line?.marker?.dispose();
        this.lines[this.screen] = undefined;
    }

    private begin(): Line {
        const { cursorX: x, cursorY, baseY } = this.term.buffer.active;
        const marker = this.screen === 'normal' ? this.term.registerMarker(0) : undefined;
        return this.lines[this.screen] ??= { typed: 0, edited: false, entered: false, x, y: baseY + cursorY, marker };
    }

    private type(count: number): void {
        const line = this.line ?? this.begin();
        line.typed += count;
        line.entered = false;
    }

    private edit(): void {
        let line = this.line ?? this.begin();
        if (line.marker?.isDisposed) {
            // Ctrl+L cleared the screen and drew the line again elsewhere.
            const { typed } = line;
            this.clear();
            line = this.begin();
            line.typed = typed;
        }
        line.edited = true;
        line.entered = false;
    }

    private key(key: string): void {
        const line = this.line;
        if (key === '\r' || key === '\n' || key === '\x03') {
            // Without a row to compare Enter is taken at its word, and so is a
            // second one: whatever the first closed is closed.
            if (!line?.edited || line.entered || !line.marker) this.clear();
            else line.entered = true;
        } else if (key === '\x7f' || key === '\b') {
            if (line) line.typed = Math.max(0, line.typed - 1);
        } else if (key === '\x15' && line) {
            line.typed = 0;
        } else if (key === '\x1a') {
            // Stops a program, which brings a new prompt, or undoes an edit.
            this.edit();
            this.line!.entered = true;
        } else if (!CONTROL.test(key)) {
            this.type(1);
        } else if (line || !HARMLESS_WHEN_EMPTY.includes(key)) {
            this.edit();
        }
    }

    /** Drop the line once the screen shows that it is gone. */
    private settle(): void {
        // A program that ended took its own line with it.
        if (this.screen === 'normal') this.lines.alternate = undefined;
        const line = this.line;
        if (!line) return;
        const { cursorX, cursorY, baseY } = this.term.buffer.active;
        // -1 once its row was cleared or scrolled out of the history.
        const start = line.marker ? line.marker.line : line.y;
        let row = baseY + cursorY;
        // Erased to the first key. The position tells a shell that had
        // expanded an abbreviation, and shows more than was typed.
        const erased = !line.edited && line.typed === 0 && cursorX === line.x && row === start;
        while (row > 0 && this.term.buffer.active.getLine(row)?.isWrapped) row--;
        if (erased || (line.entered && row > start)) this.clear();
    }
}
