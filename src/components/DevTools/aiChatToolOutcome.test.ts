// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { joinToolOutcomes, resultReportsFailure, safeToolError, stepFailed, stoppedWaiting, toolErrorText, toolFailed, TOOL_CANCELLED, TOOL_DENIED, TOOL_TARGET_CHANGED, type ToolOutcome } from './aiChatToolOutcome';
import { executePipeline } from './aiChatToolPipeline';
import type { AgentToolCall } from '../../types/tools';
import toolsSource from '../../../src-tauri/src/ai_core/tools.rs?raw';
import bridgeSource from '../../../src-tauri/src/mcp_client_bridge.rs?raw';

describe('a tool the app stopped waiting for', () => {
    // The two texts are written by the backend: if one changes there, this fails.
    it.each([
        [toolsSource, /pub const CANCELLED: &str = "([^"]+)"/],
        [bridgeSource, /HttpError::Cancelled\) => \{\s*"([A-Z_]+)"/],
    ])('is told by the text of the backend', (source, constant) => {
        const text = constant.exec(source)?.[1];
        expect(text, 'the text is found in the source').toBeTruthy();
        expect(stoppedWaiting(text)).toBe(true);
        expect(stoppedWaiting(new Error(text))).toBe(true);
    });

    it.each(['Permission denied', 'MCP_SERVER_TIMEOUT', 'the transfer was cancelled', undefined])('is not one that failed: %s', error => {
        expect(stoppedWaiting(error)).toBe(false);
    });
});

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

    // The password in plain words, as a server that echoes it sends it.
    it.each([
        '530 Login incorrect: FIXTUREWORD',
        'Authentication failed: no user with FIXTUREWORD',
        'Failed to connect: Invalid response: [530] FIXTUREWORD is wrong',
        'HTTP/1.1 401 FIXTUREWORD', 'upload failed (401): FIXTUREWORD', 'SMTP error: 535 5.7.8 FIXTUREWORD', 'HTTP 401, FIXTUREWORD',
    ])('says nothing of what the server wrote when it refused the sign-in: %s', reason => {
        const { content } = toolFailed(reason);
        expect(content).toContain('refused the sign-in');
        expect(content).not.toContain('FIXTUREWORD');
    });

    it.each([
        'Permission denied on /a', '550 /docs/401.txt: no such file', 'src/a.ts:401:7 unexpected token', 'a.ts(401,7): error TS1005',
        'Invalid response: [553] name not allowed', 'copied 401 of 500 files, then the disk was full',
    ])('keeps the reason of any other error: %s', reason => expect(safeToolError(reason)).toBe(reason));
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

    it('that did only a part of its work holds back what waited for it', async () => {
        const { ran, text } = await run(async () => ({ content: 'copied 1 of 2', status: 'reported' }));
        expect(ran).toEqual(['a']);
        expect(text).toContain('Skipped b: dependency failed (a)');
    });

    it('that ran lets the next one run', async () => {
        const { ran } = await run(async () => ({ content: 'made', status: 'ok' }));
        expect(ran).toEqual(['a', 'b']);
    });
});

describe('a result', () => {
    it.each([
        ['a listing that names an error', { entries: [{ name: 'error.log' }], errors: [] }, false],
        ['a text about failures', { content: 'the build failed with an error' }, false],
        ['a batch with nothing wrong', { copied: 2, failed: 0, errors: [] }, false],
        ['a tree with a folder it could not read', { entries: [], errors: ['/private'] }, false],
        ['success: false', { success: false, message: 'locked' }, true],
        ['a batch that left items behind', { moved: 1, failed: 1, errors: [{ file: 'a', error: 'busy' }] }, true],
        ['an upload with errors', { uploaded: 0, errors: [{ file: 'a', error: 'busy' }] }, true],
        ['a server batch with errors', { summary: { deleted: 1, errors: 2 } }, true],
        ['a tree transfer with failed files', { summary: { transferred_files: 1, failed_files: 1 } }, true],
        ['an MCP result that is an error', { content: [{ type: 'text', text: 'Permission denied' }], isError: true }, true],
        ['an MCP result that is not', { content: [{ type: 'text', text: 'error' }], isError: false }, false],
        ['a cleanup that could not delete', { deleted: 1, scan_errors: 0, delete_errors: 2 }, true],
        ['a cleanup that could not read', { deleted: 1, scan_errors: 1, delete_errors: 0 }, true],
        ['a cleanup with nothing wrong', { deleted: 1, scan_errors: 0, delete_errors: 0 }, false],
        ['a dedupe that could not act', { scan_errors: 0, action_errors: 1 }, true],
        ['a dedupe that could not hash some files', { scan_errors: 0, action_errors: 0, hash_errors: 2 }, true],
        ['a cleanup that could not cancel an abandoned upload', { scan_errors: 0, delete_errors: 0, abandoned_cancel_errors: 2 }, true],
        ['a cleanup that cancelled every abandoned upload', { scan_errors: 0, delete_errors: 0, abandoned_cancel_errors: 0 }, false],
        ['a cleanup with an unread abandoned upload list', { abandoned_error: 'prefix refused' }, true],
        ['a cleanup with an empty abandoned upload error', { abandoned_error: '', abandoned_cancel_errors: 0 }, false],
        ['a comparison done in part', { status: 'partial', files: [] }, true],
    ])('says whether it failed: %s', (_, result, failed) => expect(resultReportsFailure(result)).toBe(failed));
});

it('counts for the breaker only a tool that failed', () => {
    const ok: ToolOutcome = { content: 'error', status: 'ok' };
    expect(stepFailed([ok, TOOL_DENIED, TOOL_CANCELLED, TOOL_TARGET_CHANGED])).toBe(false);
    expect(stepFailed([ok, toolFailed('boom')])).toBe(true);
    expect(stepFailed([{ content: '', status: 'reported' }])).toBe(true);
});
