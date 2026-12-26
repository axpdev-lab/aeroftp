// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h, type ComponentProps } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ChatMessageRow } from './ChatMessageRow';
import type { Message } from './aiChatTypes';

vi.mock('../../i18n', () => ({
    useTranslation: () => (key: string, params?: Record<string, unknown>) => `${key} ${JSON.stringify(params ?? {})}`,
}));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const show = (message: Partial<Message>, isStreamingRow = false, ct: Record<string, string> = {}) => act(async () => root.render(h(ChatMessageRow, {
    message: { id: 'm', role: 'assistant', content: 'hi', timestamp: new Date(0), ...message },
    ct, t: (key: string) => key, isStreamingRow, isExpanded: false, isCopied: false, isExecutingPlan: false,
    onToggleExpand: () => {}, onCopy: () => {}, onFork: () => {}, onExecutePlan: async () => {},
    getProviderIcon: () => null, isTransferPlanResultData: () => false, TransferPlanReview: () => null,
} as unknown as ComponentProps<typeof ChatMessageRow>)));

it('names the tool above its output', async () => {
    await show({ content: 'the output', toolName: 'local_read' });
    const text = host.textContent!;
    expect(text).toContain('local_read');
    expect(text.indexOf('local_read')).toBeLessThan(text.indexOf('the output'));
});

it('shows the thinking in the colours of the theme', async () => {
    await show({ thinking: 'the thinking' }, true, { textSecondary: 'theme-text', textHover: 'theme-hover', border: 'theme-border', bgHalf: 'theme-bg' });
    const label = [...host.querySelectorAll('button')].find(button => button.textContent!.includes('ai.thinkingBlock.thinking'))!;
    const block = label.parentElement!;
    expect(block.textContent, 'setup: it is open').toContain('the thinking');
    expect([...label.classList]).toEqual(expect.arrayContaining(['theme-text', 'theme-hover']));
    expect([...block.classList]).toEqual(expect.arrayContaining(['theme-border', 'theme-bg']));
    const text = [...block.querySelectorAll('div')].find(part => part.childElementCount === 0 && part.textContent === 'the thinking')!;
    expect([...text.classList]).toContain('theme-text');
    expect([...text.parentElement!.classList], 'the line above it').toEqual(expect.arrayContaining(['border-t', 'theme-border']));
    expect(block.outerHTML).not.toMatch(/(?:text|bg|border)-gray-/);
});

describe('a long message', () => {
    const long = 'word '.repeat(200);
    const modelInfo = { modelName: 'm', providerName: 'p', providerType: 'custom' } as Message['modelInfo'];

    it('is open when it is an answer of the model', async () => {
        await show({ content: long, modelInfo });
        expect(host.textContent).not.toContain('ai.showMore');
        expect(host.innerHTML).not.toContain('max-h-[200px]');
    });

    it('is folded when it is what a tool returned', async () => {
        await show({ content: long, toolName: 'local_read' });
        expect(host.textContent).toContain('ai.showMore');
    });
});

describe('the thinking of a reply', () => {
    it('is over when it took less than half a second', async () => {
        await show({ thinking: 'hm', thinkingDuration: 0 }, true);
        expect(host.textContent).toContain('ai.thinkingBlock.thoughtFor {"seconds":0}');
    });

    it('claims no tokens of its own: the count is the one under the reply', async () => {
        await show({ thinking: 'hm', thinkingDuration: 3, tokenInfo: { inputTokens: 7001, outputTokens: 402, totalTokens: 7403 } });
        const header = [...host.querySelectorAll('button')].find(button => button.textContent!.includes('thoughtFor'))!;
        expect(header, 'setup: the header of the thinking').toBeTruthy();
        expect(header.textContent).toBe('ai.thinkingBlock.thoughtFor {"seconds":3}');
    });

    it('is over when the reply is no longer arriving', async () => {
        await show({ thinking: 'hm' }, true);
        expect(host.textContent).toContain('ai.thinkingBlock.thinking');
        await show({ thinking: 'hm' }, false);
        expect(host.textContent).toContain('ai.thinkingBlock.thoughtFor');
    });
});
