// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { StoppedTool } from '../../utils/chatHistory';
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

/** What the model is told of a tool that ending the turn did not interrupt. */
const STOPPED: Record<StoppedTool['outcome'], (tool: string) => string> = {
    unknown: tool => `${tool} had already started when the turn was stopped, so it may have run to the end. How it ended is not known`,
    finished: tool => `${tool} had already started when the turn was stopped, and it ran to the end. Its result was not kept`,
    failed: tool => `${tool} had already started when the turn was stopped, and it ended with an error. Part of its work may be done`,
};

/**
 * A message as the history sent to the model has it: with the tool its text came
 * from, the tools the user refused, or those that had started when the turn was
 * stopped. The history is replayed as text, without the calls: a model told the
 * user that it had made such a text up, and that a stopped tool had never run.
 *
 * Only the model reads the note: the chat and its export keep the message as it is,
 * and its saved copy holds the names next to the text. It is not written like a
 * call, so a model that repeats it asks for nothing. What looks like a note in the
 * text of any message loses its bracket, so the only notes are these.
 */
export function withToolNote(message: Message): Message {
    const content = withoutNotes(message.content);
    const notes = message.role !== 'assistant' ? [] : message.refusedTools?.length
        ? message.refusedTools.map(name => `[AeroFTP: the user refused ${named(name)}, so it did not run]`)
        : message.stoppedTools?.length ? message.stoppedTools.map(({ name, outcome }) => `[AeroFTP: ${STOPPED[outcome](named(name))}]`)
        : message.toolName ? [`[AeroFTP: result of ${named(message.toolName)}]`] : [];
    return { ...message, content: [...notes, content].join('\n') };
}
