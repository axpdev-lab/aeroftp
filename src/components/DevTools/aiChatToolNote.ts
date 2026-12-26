// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { Message } from './aiChatTypes';

/** The name of a tool as the note writes it. One that could start a line of its
 *  own, or be read as anything but a name, is left out. */
const named = (name: string): string => (/^[\w.:/-]{1,128}$/.test(name) ? `the tool ${name}` : 'a tool');

/** `AeroFTP` in a bracket, in any case and width, with what a reader does not see
 *  between the letters. */
const BLANK = '[\\s\\p{Cf}\\p{Mn}*_`~\\\\]*';
const NOTE_LIKE = new RegExp(`[[\uFF3B](?=${[...'aeroftp']
    .map(letter => `${BLANK}[${letter}${String.fromCodePoint(letter.codePointAt(0)! + 0xFEE0)}]`).join('')})`, 'giu');

/** `[AeroFTP]` in the name of a file or folder: closed after a filename, so it holds
 *  no note, and with a path or the rest of the name against it. A full stop after it is none. */
const IN_A_PATH = /(?:(?<=[\w./\\-])\[aeroftp[\w.-]*\]|\[aeroftp[\w.-]*\](?=\.?[\w/\\-]))/iy;

/** `text` with nothing in it that could pass for a note of the app: the file of a
 *  server can hold a line written like one. */
const withoutNotes = (text: string): string => text.replace(NOTE_LIKE, (bracket, at: number) => {
    IN_A_PATH.lastIndex = at;
    return IN_A_PATH.test(text) ? bracket : '(';
});

/**
 * A message as the history sent to the model has it: with the tool its text came
 * from, or the tools the user refused. The history is replayed as text, without
 * the calls, and a model told the user that it had made such a text up.
 *
 * Only the model reads the note: the chat, its saved copy and its export keep the
 * message as it is. It is not written like a call, so a model that repeats it asks
 * for nothing. What looks like a note in the text of any message loses its bracket,
 * so the only notes are these: a saved message does not say that a tool gave it.
 */
export function withToolNote(message: Message): Message {
    const content = withoutNotes(message.content);
    const notes = message.role !== 'assistant' ? [] : message.refusedTools?.length
        ? message.refusedTools.map(name => `[AeroFTP: the user refused ${named(name)}, so it did not run]`)
        : message.toolName ? [`[AeroFTP: result of ${named(message.toolName)}]`] : [];
    return { ...message, content: [...notes, content].join('\n') };
}
