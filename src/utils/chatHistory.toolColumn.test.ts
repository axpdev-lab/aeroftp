// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { fromToolColumn, toToolColumn } from './chatHistory';

describe('what the history keeps of the tools of a message', () => {
    it.each([
        { toolName: 'local_read' },
        { refusedTools: ['remote_edit', 'local_read'] },
        { stoppedTools: [{ id: '1', name: 'shell_execute', outcome: 'unknown' as const }, { id: '2', name: 'local_edit', outcome: 'failed' as const }] },
        { toolName: 'local_read', refusedTools: ['local_read'] },
    ])('comes back as it was: %j', tools => {
        expect(fromToolColumn(toToolColumn(tools))).toEqual(tools);
    });

    it('is nothing for a message that says nothing of tools', () => {
        expect(toToolColumn({ toolName: undefined, refusedTools: [], stoppedTools: [] })).toBeNull();
    });

    it.each([null, undefined, '', 'not json', 'null', '7', '"text"', '[]', '{"toolName":7,"refusedTools":"all","stoppedTools":{}}',
        '{"toolName":"","refusedTools":[null,{}],"stoppedTools":[null,7,{"id":"1"},{"name":"x"}]}'])('is nothing when the column holds %s', column => {
        expect(fromToolColumn(column)).toEqual({});
    });

    it('does not claim an end it cannot read', () => {
        expect(fromToolColumn('{"stoppedTools":[{"id":"1","name":"x","outcome":"done"}]}').stoppedTools).toEqual([{ id: '1', name: 'x', outcome: 'unknown' }]);
    });
});
