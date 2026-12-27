// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import { analyzeToolError, errorForModel } from './aiChatToolRetry';

describe('automatic retry of a tool after a lost answer', () => {
    it.each(['timeout', 'HTTP 502', 'HTTP 503', '429 rate limit'])('repeats a read after "%s"', error => {
        expect(analyzeToolError('remote_list', { path: '/' }, error).autoRetry).toBe(true);
        expect(analyzeToolError('local_read', { path: '/a' }, error).autoRetry).toBe(true);
    });

    it.each(['local_stat_batch', 'local_diff', 'clipboard_read'])('repeats %s, which only reads', tool => {
        expect(analyzeToolError(tool, {}, 'Request timeout').autoRetry).toBe(true);
    });

    it.each([
        'shell_execute', 'upload_files', 'remote_upload', 'remote_edit', 'local_edit', 'remote_delete',
        'coding_git_commit', 'server_exec', 'remote_versions', 'some_plugin_tool', 'set_theme', 'sync_preview',
    ])('never repeats %s by itself', tool => {
        const strategy = analyzeToolError(tool, { path: '/a' }, 'Request timeout');
        expect(strategy.autoRetry).toBeUndefined();
        expect(strategy.canRetry).toBe(false);
        expect(strategy.suggestion).toContain('may have run already');
        // The model decides the next step: it reads the warning too.
        expect(errorForModel('Request timeout', strategy)).toContain('may have run already');
    });

    it('adds nothing to an error of a call that did not run twice', () => {
        const strategy = analyzeToolError('remote_list', { path: '/' }, 'Request timeout');
        expect(errorForModel('Request timeout', strategy)).toBe('Request timeout');
    });
});
