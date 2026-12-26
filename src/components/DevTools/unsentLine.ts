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
// What a shell shows while it waits for the rest of a command: `> ` in bash and
// sh, `quote> ` or `for> ` in zsh, `>> ` in PowerShell, `More? ` in cmd. fish
// shows nothing, and a row with nothing on it is no prompt either.
const CONTINUATION = /^(?:[\w ]*>{1,2}|More\?|\.{3})?\s*$/;

interface Line {
    /** Characters typed and not erased. */
    typed: number;
    /** A key whose effect only the shell knows: history, completion, search. */
    edited: boolean;
    /** Enter was the last key, with the cursor there: `below` counts the rows
     *  from the first key, `text` is what its row showed. It may only have picked an entry of a menu, as in the
     *  history search of fzf, or the shell may wait for the rest of the command,
     *  so the screen has to confirm it. */
    entered?: { x: number; below: number; text: string; again: boolean };
    /** What was on the row before the first key. */
    prompt: string;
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
 * A line is gone once a new prompt shows below it. A prompt that reads as the
 * continuation of a command (`> `) confirms nothing by itself: there it takes
 * a second Enter.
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
        return this.lines[this.screen] ??= { typed: 0, edited: false, prompt: this.row(baseY + cursorY).text, x, y: baseY + cursorY, marker };
    }

    /** The line of the screen that `row` is part of, which may wrap: where it
     *  starts, and its text up to the cursor. */
    private row(row: number): { start: number; text: string } {
        const { active } = this.term.buffer;
        const cursor = active.baseY + active.cursorY;
        let start = row;
        while (start > 0 && active.getLine(start)?.isWrapped) start--;
        const text = active.getLine(start)?.translateToString(false, 0, start === cursor ? active.cursorX : undefined) ?? '';
        return { start, text };
    }

    /** Rows from the first key to the cursor. */
    private below(line: Line): number {
        const { cursorY, baseY } = this.term.buffer.active;
        // -1 once its row was cleared or scrolled out of the history.
        return baseY + cursorY - (line.marker ? line.marker.line : line.y);
    }

    private type(count: number): void {
        const line = this.line ?? this.begin();
        line.typed += count;
        line.entered = undefined;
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
        line.entered = undefined;
    }

    private key(key: string): void {
        const line = this.line;
        if (key === '\r' || key === '\n' || key === '\x03') {
            // Ctrl+C on a line only typed, and a second one after any key, leave
            // the shell at a new prompt.
            if (key === '\x03' && (!line?.edited || line.entered)) this.clear();
            else if (line) this.enter(line);
        } else if (key === '\x7f' || key === '\b') {
            if (line) line.typed = Math.max(0, line.typed - 1);
        } else if (key === '\x15' && line) {
            line.typed = 0;
        } else if (key === '\x1a') {
            // Stops a program, which brings a new prompt, or undoes an edit.
            this.edit();
            this.enter(this.line!);
        } else if (!CONTROL.test(key)) {
            this.type(1);
        } else if (line || !HARMLESS_WHEN_EMPTY.includes(key)) {
            this.edit();
        }
    }

    private enter(line: Line): void {
        const { cursorX, cursorY, baseY } = this.term.buffer.active;
        line.entered = line.entered
            ? { ...line.entered, again: true }
            : { x: cursorX, below: this.below(line), text: this.row(baseY + cursorY).text, again: false };
    }

    /** Drop the line once the screen shows that it is gone. */
    private settle(): void {
        // A program that ended took its own line with it.
        if (this.screen === 'normal') this.lines.alternate = undefined;
        const line = this.line;
        if (!line) return;
        const { cursorX, cursorY, baseY } = this.term.buffer.active;
        const below = this.below(line);
        // Erased to the first key. The position tells a shell that had
        // expanded an abbreviation, and shows more than was typed.
        const erased = !line.edited && line.typed === 0 && cursorX === line.x && below === 0;
        if (erased || (line.entered && this.confirmed(line, line.entered, cursorX, baseY + cursorY, below))) this.clear();
    }

    /** Whether a new prompt shows below the line. */
    private confirmed(line: Line, entered: NonNullable<Line['entered']>, x: number, cursor: number, below: number): boolean {
        const { start, text } = this.row(cursor);
        // The shell has drawn nothing since: the cursor is still in the menu.
        // Unless the prompt of before the first key is back, on the last row of
        // the alternate screen, where a new one lands on the same spot.
        if (below === entered.below && x === entered.x
            && (line.marker || line.edited || text !== line.prompt || entered.text === line.prompt)) return false;
        // The alternate screen (tmux) scrolls with no marker to tell by. There
        // the same prompt with a text after it is the entry a menu left on it.
        if (!line.marker && line.prompt.trim() && text !== line.prompt && text.startsWith(line.prompt)) return false;
        if (line.marker && below - (cursor - start) <= 0) return false;
        return !CONTINUATION.test(text) || (text === line.prompt && entered.again);
    }
}
