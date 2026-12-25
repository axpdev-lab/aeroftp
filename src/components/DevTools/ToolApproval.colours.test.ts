// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, it, vi } from 'vitest';
import type { AgentToolCall } from '../../types/tools';
import { BatchToolApproval } from './BatchToolApproval';
import { ToolApproval } from './ToolApproval';

vi.mock('../../i18n', () => {
    const t = (key: string) => key;
    return { useTranslation: () => t, useI18n: () => ({ t }) };
});
vi.mock('../../hooks/useTauriListener', () => ({
    createTauriListener: () => () => {},
    useTauriListener: (_: string, listener: (event: { payload: unknown }) => void) => { progress.push(listener); },
}));
const progress = vi.hoisted(() => [] as Array<(event: { payload: unknown }) => void>);

const checked = { valid: false, errors: ['an error'], warnings: ['a warning'] };
const calls = [
    { toolName: 'remote_delete', args: { path: '/a', other: 'x' }, status: 'pending' },
    { toolName: 'remote_upload', args: { path: '/a', other: 'x' }, status: 'pending', validation: checked },
    { toolName: 'remote_edit', args: { path: '/a', find: 'old', replace: 'new' }, status: 'pending' },
    { toolName: 'remote_edit', args: { path: '/fails', find: 'old', replace: 'new' }, status: 'pending' },
    { toolName: 'coding_apply_patch', args: { patch: '--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\n' }, status: 'pending' },
    { toolName: 'coding_checkpoint_restore', args: { checkpoint_id: 'c', paths: ['a'] }, status: 'pending' },
    { toolName: 'coding_git_commit', args: { message: 'm', paths: ['a'] }, status: 'pending' },
    { toolName: 'coding_run_checks', args: { check: 'tsc' }, status: 'pending' },
    { toolName: 'coding_verify', args: { checks: ['tsc'] }, status: 'pending' },
    { toolName: 'remote_list', args: { path: '/a' }, status: 'executing' },
    { toolName: 'remote_list', args: { path: '/a' }, status: 'completed', result: 'a result' },
    { toolName: 'remote_list', args: { path: '/a' }, status: 'error', error: 'went wrong' },
].map((call, index) => ({ id: `call-${index}`, ...call })) as unknown as AgentToolCall[];

const none = () => {};
const previewEdit = async (args: Record<string, unknown>) => {
    if (args.path === '/fails') throw 'no preview';
    return { success: true, original: 'same\nold\n', modified: 'same\nnew\n' };
};

/** A text colour made for a dark ground, in the themes that are not dark. */
const LIGHT_TEXT = /^text-(white|[a-z]+-(50|100|200|300|400))(\/\d+)?$/;
/** A ground of its own, dark in the themes that are not dark. */
const DARK_GROUND = /^(bg-[a-z]+-(600|700|800|900)|tool-approval-allow)$/;

// The box is light in the light themes, but its text, and the text of the
// previews in it, was the one of the dark themes: what the user is asked to
// approve could not be read.
it.each([
    ['one call', (call: AgentToolCall) => h(ToolApproval, { toolCall: call, onApprove: none, onReject: none, allowSessionApproval: true, previewEdit })],
    ['several', (call: AgentToolCall) => h(BatchToolApproval, { toolCalls: [call], onApproveAll: none, onApproveSingle: none, onRejectAll: none, previewEdit })],
])('the approval of %s has light text only on a dark ground', async (_, box) => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    const host = document.createElement('div');
    document.body.append(host);
    const root = createRoot(host);
    await act(async () => root.render(h('div', null, calls.map(call => h('section', { key: call.id }, box(call))))));
    await act(async () => progress.forEach(listener => listener({ payload: { tool: 'remote_list', current: 1, total: 2, item: 'progress' } })));
    await act(async () => host.querySelectorAll<HTMLElement>('button[aria-expanded="false"]').forEach(button => button.click()));
    for (const shown of ['other:', 'a warning', 'no preview', 'same', 'progress', 'went wrong']) expect(host.textContent, 'setup').toContain(shown);

    const onDark = (element: Element | null): boolean =>
        !!element && element !== host && ([...element.classList].some(name => DARK_GROUND.test(name)) || onDark(element.parentElement));
    const unreadable = [...host.querySelectorAll('*')]
        .filter(element => [...element.classList].some(name => LIGHT_TEXT.test(name)) && !onDark(element))
        .map(element => element.getAttribute('class'));
    await act(async () => root.unmount());
    host.remove();
    expect([...new Set(unreadable)]).toEqual([]);
});
