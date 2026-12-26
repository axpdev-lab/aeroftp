// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it, vi } from 'vitest';
import { createToolRuns, keepLateOutcome, stoppedToolsMessage, withKeptOutcomes, withLateOutcome } from './aiChatStoppedTools';

const t = (key: string, params?: Record<string, string | number>) => (params ? `${key}(${params.tool})` : key);
const named = (tools: Array<{ name: string; outcome: string }>) => tools.map(({ name, outcome }) => [name, outcome]);

describe('the tools of a turn that ends', () => {
    it('are those that started and have not given their result', () => {
        const runs = createToolRuns(vi.fn());
        const open = (name: string, turn?: string) => { const run = runs.open(name, turn); run.started(); return run; };
        open('running', 'a');
        open('shown', 'a').close();
        open('of another turn', 'b');
        open('of no turn');
        runs.open('still asked', 'a').ended('failed');
        expect(named(runs.leave('a'))).toEqual([['running', 'unknown']]);
        expect(runs.leave('a'), 'each is said once').toEqual([]);
        expect(runs.leave(null)).toEqual([]);
    });

    it('come with their end when it is known already', () => {
        const late = vi.fn();
        const runs = createToolRuns(late);
        const [done, broken, again] = ['done', 'broken', 'again'].map(name => runs.open(name, 'a'));
        for (const run of [done, broken, again]) run.started();
        done.ended('finished');
        broken.ended('failed');
        again.ended('failed');
        again.started();
        expect(named(runs.leave('a'))).toEqual([['done', 'finished'], ['broken', 'failed'], ['again', 'unknown']]);
        expect(late).not.toHaveBeenCalled();
    });

    it('are heard of once when they end later', () => {
        const late = vi.fn();
        const runs = createToolRuns(late);
        const run = runs.open('slow', 'a');
        run.started();
        const [{ id }] = runs.leave('a');
        run.ended('finished');
        run.ended('finished');
        run.close();
        expect(late.mock.calls).toEqual([[id, 'finished']]);
    });
});

describe('what the chat says of them', () => {
    const tools = [{ id: '1', name: 'one', outcome: 'unknown' as const }, { id: '2', name: 'two', outcome: 'unknown' as const }];
    const message = stoppedToolsMessage(tools, t);
    const other = { ...message, id: 'other', stoppedTools: undefined, content: 'text' };

    it('has a paragraph for each', () => {
        expect(message.content).toBe('ai.stoppedTool.unknown(one)\n\nai.stoppedTool.unknown(two)');
    });

    it('follows the end of each, in every copy', () => {
        const copy = { ...message, id: 'copy' };
        const after = withLateOutcome([other, message, copy], '2', 'failed', t);
        expect(after[0]).toBe(other);
        for (const one of after.slice(1)) {
            expect(one.content).toBe('ai.stoppedTool.unknown(one)\n\nai.stoppedTool.failed(two)');
            expect(named(one.stoppedTools!)).toEqual([['one', 'unknown'], ['two', 'failed']]);
        }
        expect(after.map(one => one.id)).toEqual(['other', message.id, 'copy']);
    });

    it('has the ends that came while it was closed, once it is open again', () => {
        keepLateOutcome('1', 'finished');
        keepLateOutcome('of another chat', 'failed');
        const after = withKeptOutcomes([other, message], t);
        expect(after[0]).toBe(other);
        expect(named(after[1].stoppedTools!)).toEqual([['one', 'finished'], ['two', 'unknown']]);
        expect(after[1].content).toBe('ai.stoppedTool.finished(one)\n\nai.stoppedTool.unknown(two)');
        expect(withKeptOutcomes(after, t), 'nothing new to say').toBe(after);
    });

    it('leaves another chat as it is', () => {
        const chat = [other];
        expect(withLateOutcome(chat, '1', 'finished', t)).toBe(chat);
    });
});
