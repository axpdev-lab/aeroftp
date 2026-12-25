// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { AIChat } from './AIChat';
import { getDefaultAISettings, type AIProviderType } from '../../types/ai';

type Chunk = { content: string; done: boolean; thinking?: string };
const backend = vi.hoisted(() => ({ calls: [] as string[], settings: '', stream: undefined as ((event: { payload: unknown }) => void) | undefined }));
const chat = vi.hoisted(() => ({ said: [] as Array<{ role: string; content: string; thinking?: string }> }));
const conversations = vi.hoisted(() => ({
    messages: [], conversations: [], activeConversationId: null, showHistory: false, showExportMenu: false,
    expandedMessages: new Set<string>(), activeBranchId: null, messagesRef: { current: [] }, conversationsRef: { current: [] },
    setMessages: (update: unknown) => { if (typeof update === 'function') chat.said = update(chat.said); },
    setConversations: vi.fn(), setShowHistory: vi.fn(), setShowExportMenu: vi.fn(), setExpandedMessages: vi.fn(),
    persistConversation: vi.fn(), startNewChat: vi.fn(), switchConversation: vi.fn(), handleDeleteConversation: vi.fn(),
    loadChatHistory: vi.fn(), exportConversation: vi.fn(), conversationUsageKey: () => 'test',
    forkConversation: vi.fn(), switchBranch: vi.fn(), deleteBranch: vi.fn(),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args?: Record<string, unknown>) => {
    backend.calls.push(command);
    if (command === 'get_credential') return args?.account === 'config_ai_settings' ? backend.settings : 'FIXTURE-KEY';
    if (command === 'list_plugins') return [];
    if (command === 'provider_gui_owner') return { target: 1, owner: '1:1', holds: true, account: '1:1' };
    return undefined;
}) }));
vi.mock('../../i18n', () => {
    const t = (key: string) => key;
    return { useTranslation: () => t, useI18n: () => ({ t }) };
});
vi.mock('../../hooks/useTauriListener', () => ({
    createTauriListener: (name: string, handler: (event: { payload: unknown }) => void) => { if (name.startsWith('ai-stream-')) backend.stream = handler; return () => {}; },
    useTauriListener: () => {},
}));
vi.mock('./useAIChatConversations', () => ({ useAIChatConversations: () => conversations }));
vi.mock('./useAIChatImages', () => ({ useAIChatImages: () => ({
    attachedImages: [], handleImagePick: vi.fn(), handlePaste: vi.fn(), removeImage: vi.fn(), clearImages: vi.fn(),
}) }));
vi.mock('./useAgentMemory', () => ({ useAgentMemory: () => ({ memory: '', searchMemory: async () => '', refreshMemory: vi.fn() }) }));
vi.mock('./useKeyboardShortcuts', () => ({ useKeyboardShortcuts: () => {}, getDefaultShortcuts: () => ({}) }));
vi.mock('./aiChatMcp', () => ({
    MCP_SERVERS_CHANGED: 'mcp-servers-changed', mcpSnapshotLoader: () => ({ load: vi.fn(), reset: vi.fn(), stop: vi.fn() }),
    notifyMcpServersChanged: vi.fn(), runMcpTool: vi.fn(),
}));
vi.mock('../AISettings', () => ({ AISettingsPanel: () => null }));
vi.mock('./AIChatHeader', () => ({ AIChatHeader: () => null }));
vi.mock('./ChatSearchOverlay', () => ({ ChatSearchOverlay: () => null }));
vi.mock('./ChatHistoryManager', () => ({ ChatHistoryManager: () => null }));
vi.mock('./PromptTemplateSelector', () => ({ default: () => null }));
vi.mock('./TokenBudgetIndicator', () => ({ TokenBudgetIndicator: () => null }));

let root: Root;
let host: HTMLDivElement;
let fixtures = 0;
const pause = (ms: number) => act(async () => { await new Promise(resolve => setTimeout(resolve, ms)); });
const arrives = (chunk: Chunk) => act(async () => { backend.stream!({ payload: chunk }); });
const reply = () => chat.said.filter(message => message.role === 'assistant').map(message => message.content).join('\n');

async function ask(type: AIProviderType, timeout?: number) {
    const settings = getDefaultAISettings();
    const provider = `t${++fixtures}`;
    settings.providers = [{ id: provider, name: 'Fixture', type, baseUrl: 'http://127.0.0.1:1', isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    settings.models = [{ id: 'm', providerId: provider, name: 'fixture-model', displayName: 'Fixture', isEnabled: true, isDefault: true,
        maxTokens: 4096, supportsStreaming: true, supportsTools: false, supportsVision: false }];
    settings.advancedSettings = { ...settings.advancedSettings, streamingTimeoutSecs: timeout };
    backend.settings = JSON.stringify(settings);
    await act(async () => root.render(h(AIChat, {})));
    await pause(20);
    const input = host.querySelector('textarea')!;
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(input, 'hello');
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => { input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); });
    for (let i = 0; i < 50 && !backend.stream; i++) await pause(10);
    expect(backend.calls).toContain('ai_chat_stream');
}

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    Element.prototype.scrollIntoView = () => {};
    localStorage.clear();
    Object.assign(backend, { calls: [], stream: undefined });
    chat.said = [];
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    vi.restoreAllMocks();
    await act(async () => root.unmount());
    host.remove();
});

it('keeps a reply that goes on for longer than the timeout', async () => {
    await ask('custom', 0.6);
    // Reasoning counts as a sign of life too.
    for (const chunk of [{ content: '', done: false, thinking: 'hm' }, { content: 'one ', done: false }, { content: 'two ', done: false }]) { await pause(300); await arrives(chunk); }
    await pause(300);
    await arrives({ content: 'three', done: true });
    await pause(20);
    expect(backend.calls).not.toContain('ai_cancel_stream');
    expect(reply()).toBe('one two three');
});

it('gives up on a stream that goes silent, and stops it', async () => {
    await ask('custom', 0.3);
    await arrives({ content: 'one', done: false });
    await pause(600);
    expect(backend.calls).toContain('ai_cancel_stream');
    expect(reply()).toMatch(/^one\n\n\[Stream timeout/);
});

it.each([['ollama', 600_000], ['custom', 120_000]] as const)('waits for %s as long as its default says', async (type, expected) => {
    const timers = vi.spyOn(globalThis, 'setTimeout');
    await ask(type);
    expect(timers.mock.calls.map(call => call[1])).toContain(expected);
    await arrives({ content: 'done', done: true });
});
