// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { Message } from './aiChatTypes';

/** The name of a tool as the note writes it. One that could start a line of its
 *  own, or be read as anything but a name, is left out. */
const named = (name: string): string => (/^[\w.:/-]{1,128}$/.test(name) ? `the tool ${name}` : 'a tool');

/**
 * A message as the history sent to the model has it: with the tool its text came
 * from, or the tools the user refused. The history is replayed as text, without
 * the calls, and a model told the user that it had made such a text up.
 *
 * Only the model reads the note: the chat, its saved copy and its export keep the
 * message as it is. It is not written like a call, so a model that repeats it asks
 * for nothing.
 */
export function withToolNote(message: Message): Message {
    if (message.role !== 'assistant') return message;
    const notes = message.refusedTools?.length
        ? message.refusedTools.map(name => `[AeroFTP: the user refused ${named(name)}, so it did not run]`)
        : message.toolName ? [`[AeroFTP: result of ${named(message.toolName)}]`] : [];
    return notes.length > 0 ? { ...message, content: [...notes, message.content].join('\n') } : message;
}
