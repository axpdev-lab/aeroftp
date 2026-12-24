// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { joinToolOutcomes, toolErrorText, toolFailed, type ToolOutcome } from './aiChatToolOutcome';
import { executePipeline } from './aiChatToolPipeline';
import type { AgentToolCall } from '../../types/tools';

describe('the text of a tool error', () => {
    it.each([
        ['a backend string', 'No such file: /a', 'No such file: /a'],
        ['an Error', new Error('boom'), 'boom'],
        ['a structured error', { code: 5, detail: 'locked' }, '{"code":5,"detail":"locked"}'],
        ['nothing', undefined, 'undefined'],
    ])('reads %s', (_, error, text) => expect(toolErrorText(error)).toBe(text));

    it('reaches the model without the credentials in it, and keeps the path', () => {
        const { content } = toolFailed('GET /docs/a.txt failed: Authorization: Bearer FIXTURETOKEN123456 password=FIXTUREWORD');
        expect(content).toContain('/docs/a.txt failed');
        expect(content).not.toContain('FIXTURETOKEN123456');
        expect(content).not.toContain('FIXTUREWORD');
    });
});

describe('a step of the pipeline', () => {
    const call = (id: string, dependsOn?: string[]): AgentToolCall => ({ id, toolName: id, args: {}, status: 'approved', dependsOn });
    const run = (first: () => Promise<ToolOutcome>) => {
        const ran: string[] = [];
        return executePipeline([{ tools: [call('a')] }, { tools: [call('b', ['a'])] }], tool => {
            ran.push(tool.id);
            return tool.id === 'a' ? first() : Promise.resolve({ content: 'done', status: 'ok' });
        }).then(outcomes => ({ ran, text: joinToolOutcomes(outcomes) }));
    };

    it('that threw is reported with its error, and what waited for it is skipped', async () => {
        const { ran, text } = await run(() => Promise.reject('disk full'));
        expect(ran).toEqual(['a']);
        expect(text).toContain('Error: disk full');
        expect(text).toContain('Skipped b: dependency failed (a)');
    });

    it('that ran lets the next one run', async () => {
        const { ran } = await run(async () => ({ content: 'made', status: 'ok' }));
        expect(ran).toEqual(['a', 'b']);
    });
});
