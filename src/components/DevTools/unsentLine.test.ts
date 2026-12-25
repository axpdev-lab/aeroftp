// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { Terminal } from '@xterm/xterm';
import { beforeEach, describe, expect, it } from 'vitest';
import { UnsentLine } from './unsentLine';

const PROMPT = '~/project $ ';
let term: Terminal;
let line: UnsentLine;
/** What the shell draws. */
const shell = (output: string) => new Promise<void>(resolve => term.write(output, resolve));
/** Keys and what the shell draws for them. */
const keys = async (data: string, echo = data) => {
    line.input(data);
    await shell(echo);
};

beforeEach(async () => {
    term = new Terminal({ cols: 40, rows: 10, scrollback: 50, allowProposedApi: true });
    line = new UnsentLine(term);
    await shell(`welcome\r\n${PROMPT}`);
});

it('starts empty, and stays so for what xterm answers by itself', () => {
    expect(line.isEmpty()).toBe(true);
    line.input('\x1b[24;80R');
    line.input('\x1b[I');
    expect(line.isEmpty()).toBe(true);
});

it.each([['Enter', '\r', 'gone\r\n'], ['Ctrl+C', '\x03', '^C\r\n']])('is not empty from the first letter until %s', async (_key, key, output) => {
    await keys('rm -rf build/');
    expect(line.isEmpty()).toBe(false);
    await keys(key, output + PROMPT);
    expect(line.isEmpty()).toBe(true);
});

it.each([['Backspace', ['\x7f', '\x7f']], ['Ctrl+U', ['\x15']]])('is empty again once erased with %s', async (_key, erase) => {
    await keys('ls');
    for (const key of erase) {
        expect(line.isEmpty()).toBe(false);
        await keys(key, erase.length > 1 ? '\b \b' : '\b\b\x1b[K');
    }
    expect(line.isEmpty()).toBe(true);
});

it('is not empty when the shell had put in more than was typed and erased', async () => {
    // An abbreviation of fish: "gco " becomes "git checkout ".
    await keys('gco');
    await keys(' ', '\b\b\bgit checkout ');
    for (let i = 0; i < 4; i++) await keys('\x7f', '\b \b');
    expect(line.isEmpty()).toBe(false);
});

it('is not empty while a password is typed, which is not drawn', async () => {
    await keys('hunter2', '');
    expect(line.isEmpty()).toBe(false);
    await keys('\r', `\r\n${PROMPT}`);
    expect(line.isEmpty()).toBe(true);
});

it.each([
    ['one line', '\x1b[200~rm -rf build/\x1b[201~', false],
    ['more lines, which wait in the prompt', '\x1b[200~cd build\rrm -rf .\x1b[201~', false],
    ['lines submitted one by one', 'cd build\rrm -rf .', false],
    ['lines that are all submitted', 'cd build\rrm -rf .\r', true],
])('knows a paste: %s', async (_what, data, empty) => {
    line.input(data);
    await shell(data.replace(/\r/g, `\r\n${PROMPT}`));
    expect(line.isEmpty()).toBe(empty);
});

it('is not empty after Enter until the shell has drawn something', async () => {
    await keys('ls');
    line.input('\r');
    expect(line.isEmpty()).toBe(false);
    await shell(`\r\nnotes\r\n${PROMPT}`);
    expect(line.isEmpty()).toBe(true);
});

describe('after Enter on a command that goes on', () => {
    it.each([
        ['bash, a backslash', 'rm -rf \\', '> '], ['bash, an open quote', 'echo "rm', '> '], ['zsh, an open quote', "echo 'rm", 'quote> '],
        ['zsh, a loop', 'for f in *; do', 'for> '], ['PowerShell', 'Remove-Item `', '>> '], ['cmd', 'del ^', 'More? '], ['fish', 'rm -rf \\', '            '],
    ])('is not empty until the prompt is back (%s)', async (_what, command, continuation) => {
        await keys(command);
        await keys('\r', `\r\n${continuation}`);
        expect(line.isEmpty()).toBe(false);
        // An empty line closes no quote.
        await keys('\r', `\r\n${continuation}`);
        expect(line.isEmpty()).toBe(false);
        await keys('build/');
        await keys('\r', `\r\n${PROMPT}`);
        expect(line.isEmpty()).toBe(true);
    });

    it('is empty as soon as Ctrl+C gave it up', async () => {
        await keys('rm -rf \\\r', 'rm -rf \\\r\n> ');
        await keys('\x03', `^C\r\n${PROMPT}`);
        expect(line.isEmpty()).toBe(true);
    });

    it('takes a second Enter where the prompt itself is "> "', async () => {
        await shell('\r\n> ');
        await keys('ls');
        await keys('\r', '\r\nnotes\r\n> ');
        expect(line.isEmpty()).toBe(false);
        await keys('\r', '\r\n> ');
        expect(line.isEmpty()).toBe(true);
    });

    it('is empty at a prompt that changed with the folder', async () => {
        await keys('cd build');
        await keys('\r', '\r\n~/project/build $ ');
        expect(line.isEmpty()).toBe(true);
    });
});

describe('after a key whose effect only the shell knows', () => {
    it('is empty once a command from the history has run', async () => {
        await keys('\x1b[A', 'make clean');
        expect(line.isEmpty()).toBe(false);
        await keys('\r', `\r\nremoved\r\n${PROMPT}`);
        expect(line.isEmpty()).toBe(true);
    });

    it('is empty once a long command that wraps has run, at the bottom of a full history', async () => {
        await shell('\r\nx'.repeat(80) + `\r\n${PROMPT}`);
        await keys('\x1b[A', 'y'.repeat(60));
        expect(line.isEmpty()).toBe(false);
        await keys('\r', '\r\n' + 'x\r\n'.repeat(80) + PROMPT);
        expect(line.isEmpty()).toBe(true);
    });

    it('is empty once the command cleared the screen', async () => {
        await keys('\x1b[A', 'clear');
        await keys('\r', `\r\n\x1b[H\x1b[2J\x1b[3J${PROMPT}`);
        expect(line.isEmpty()).toBe(true);
    });

    // The history search of fzf draws its list under the prompt, erases it and
    // puts the entry at the prompt: that Enter submitted nothing.
    it.each([['a short', 'rm -rf build/'], ['a wrapping', 'rm -rf build/' + 'z'.repeat(60)]])('is not empty when Enter only picked %s entry of a menu', async (_what, entry) => {
        await keys('\x12', '\r\n\r\n\r\n\x1b[2A> ');
        await keys('rm');
        line.input('\r');
        // The menu is still there, and then half gone.
        expect(line.isEmpty()).toBe(false);
        await shell('\x1b[G\x1b[J');
        expect(line.isEmpty()).toBe(false);
        await shell(`\x1b[A\r${PROMPT}${entry}`);
        expect(line.isEmpty()).toBe(false);
        await keys('\r', `\r\n${PROMPT}`);
        expect(line.isEmpty()).toBe(true);
    });

    it('never takes more than an Enter that brings the prompt, or a second Ctrl+C', async () => {
        await keys('\x1b[D', '');
        await keys('\r', '');
        expect(line.isEmpty()).toBe(false);
        await keys('\r', `\r\n${PROMPT}`);
        expect(line.isEmpty()).toBe(true);
        await keys('\x1b[D', '');
        await keys('\x03', '');
        expect(line.isEmpty()).toBe(false);
        await keys('\x03', '');
        expect(line.isEmpty()).toBe(true);
    });

    it('is not empty when Alt+Enter added a line', async () => {
        await keys('echo a');
        await keys('\x1b\r', '\r\n');
        expect(line.isEmpty()).toBe(false);
    });

    it('is not empty when Ctrl+L drew the line again', async () => {
        await keys('rm -rf build/');
        await keys('\x0c', `\x1b[H\x1b[2J${PROMPT}rm -rf build/`);
        expect(line.isEmpty()).toBe(false);
    });
});

it('is empty after Ctrl+Z stopped a program, not after it undid an edit', async () => {
    await keys('\x1a', `^Z\r\nstopped\r\n${PROMPT}`);
    expect(line.isEmpty()).toBe(true);
    await keys('\x1a', 'rm -rf build/');
    expect(line.isEmpty()).toBe(false);
});

it('knows a command that goes on in tmux too, on its last row', async () => {
    await shell(`\x1b[?1049h\x1b[10;1H${PROMPT}`);
    await keys('rm -rf \\');
    await keys('\r', '\r\n> ');
    expect(line.isEmpty()).toBe(false);
    await keys('build/');
    await keys('\r', `\r\n${PROMPT}`);
    expect(line.isEmpty()).toBe(true);
});

describe('on the last row of tmux, where a new prompt lands on the spot of the Enter', () => {
    const TYPED = 'echo ' + 'x'.repeat(35);
    beforeEach(async () => {
        await shell(`\x1b[?1049h\x1b[10;1H${PROMPT}`);
        await keys(TYPED);
        line.input('\r');
    });

    it('is empty once the command has run', async () => {
        expect(line.isEmpty()).toBe(false);
        const { cursorX, cursorY } = term.buffer.active;
        await shell(`\r\n${'x'.repeat(35)}\r\n${PROMPT}`);
        expect([term.buffer.active.cursorX, term.buffer.active.cursorY]).toEqual([cursorX, cursorY]);
        expect(line.isEmpty()).toBe(true);
    });

    it('is not empty while the row there shows something else', async () => {
        await shell(`\r\n${'y'.repeat(12)}`);
        expect(line.isEmpty()).toBe(false);
    });
});

it.each([['a short', 'rm -rf build/'], ['a wrapping', 'rm -rf build/' + 'z'.repeat(60)]])('is not empty in tmux when Enter only picked %s entry of a menu', async (_what, entry) => {
    await shell(`\x1b[?1049h\x1b[3;1H${PROMPT}`);
    await keys('\x12', '\r\n\r\n\r\n\x1b[2A> ');
    await keys('rm');
    line.input('\r');
    await shell(`\x1b[G\x1b[J\x1b[A\r${PROMPT}${entry}`);
    expect(line.isEmpty()).toBe(false);
    await keys('\r', `\r\n${PROMPT}`);
    expect(line.isEmpty()).toBe(true);
});

it('is not empty in tmux when the prompt of a menu comes back before the entry', async () => {
    await shell(`\x1b[?1049h\x1b[10;1H${PROMPT}`);
    // The menu takes the row, with its cursor where the prompt ended.
    await keys('\x12', '\r\x1b[Kfind      > ');
    line.input('\r');
    await shell(`\r\x1b[K${PROMPT}`);
    expect(line.isEmpty()).toBe(false);
});

it('is not empty in tmux while the keys before Enter are not drawn yet', async () => {
    await shell(`\x1b[?1049h\x1b[10;1H${PROMPT}`);
    line.input('\x12');
    line.input('\r');
    expect(line.isEmpty()).toBe(false);
});

it('leaves what was typed in a program with the program', async () => {
    await keys('less notes\r', '\r\n\x1b[?1049h');
    await keys('/word');
    expect(line.isEmpty()).toBe(false);
    await keys('q', `\x1b[?1049l${PROMPT}`);
    expect(line.isEmpty()).toBe(true);
});

it('keeps the line it had when a program was opened over it', async () => {
    await keys('rm -rf build/');
    await shell('\x1b[?1049h');
    line.input('q');
    await shell('\x1b[?1049l');
    expect(line.isEmpty()).toBe(false);
});

it('starts empty again in a new shell', () => {
    line.input('rm -rf build/');
    line.reset();
    expect(line.isEmpty()).toBe(true);
});
