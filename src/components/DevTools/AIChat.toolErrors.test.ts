// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { buildToolRegistry } from './aiChatToolRegistry';
import { AIChat } from './AIChat';
import type { Message } from './aiChatTypes';
import { getDefaultAISettings } from '../../types/ai';
import { loadSession, saveMessage } from '../../utils/chatHistory';

type Call = { command: string; args?: Record<string, unknown> };
const backend = vi.hoisted(() => ({
    calls: [] as Call[], epoch: 4, owner: '1:1', account: '1:1', holds: true, ownerRead: true, answers: [] as unknown[], settings: '', settingsRead: undefined as Promise<void> | undefined, approval: { approvalRequired: false } as Record<string, unknown>,
    grant: (): Promise<unknown> => new Promise(() => {}),
    tool: (async () => ({ success: true })) as (args: Record<string, unknown>) => Promise<unknown>,
    delegate: (async () => undefined) as () => Promise<unknown>,
    /** The chunks of a streamed answer, and the listener they go to. */
    stream: [] as Array<Record<string, unknown>>, streamError: undefined as string | undefined, listener: undefined as ((event: { payload: unknown }) => void) | undefined,
    /** The saved chat the history gives back. */
    session: undefined as unknown,
}));
const mcp = vi.hoisted(() => ({ reset: vi.fn(), offer: (_: unknown[]) => {} }));
const plugins = [{ id: 'plug', name: 'Plug', version: '1', author: 'a', enabled: true, tools: [{ name: 'slow_plugin', description: 'slow plugin', command: 'x', integrity: 'y', dangerLevel: 'medium', parameters: [] }] }];
const chat = vi.hoisted(() => ({ said: [] as Array<{ role: string; content: string }> }));
const conversations = vi.hoisted(() => ({
    // One message, so the list with the approvals is on screen instead of the welcome page.
    messages: [{ id: 'first', role: 'user', content: 'first', timestamp: new Date(0) }] as Array<{ id: string; role: string; content: string; timestamp: Date }>, conversations: [], activeConversationId: null,
    showHistory: false, showExportMenu: false, expandedMessages: new Set<string>(), activeBranchId: null,
    messagesRef: { current: [] }, conversationsRef: { current: [] },
    setMessages: (update: unknown) => { if (typeof update === 'function') chat.said = update(chat.said); },
    setConversations: vi.fn(), setShowHistory: vi.fn(), setShowExportMenu: vi.fn(),
    setExpandedMessages: vi.fn(), persistConversation: vi.fn(), startNewChat: vi.fn(), switchConversation: vi.fn(),
    handleDeleteConversation: vi.fn(), loadChatHistory: vi.fn(), exportConversation: vi.fn(), conversationUsageKey: () => 'test',
    forkConversation: vi.fn(), switchBranch: vi.fn(), deleteBranch: vi.fn(),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args?: Record<string, unknown>) => {
    backend.calls.push({ command, args });
    if (command === 'get_credential' && args?.account === 'config_ai_settings') await backend.settingsRead;
    if (command === 'get_credential') return args?.account === 'config_ai_settings' ? backend.settings : 'FIXTURE-KEY';
    if (command === 'list_plugins') return plugins;
    if (command === 'prepare_plugin_tool_approval') return { approvalRequired: false };
    if (command === 'execute_plugin_tool' || command === 'mcp_client_tool_call') return backend.tool(args ?? {});
    if (command === 'mcp_client_tool_prepare') return { approvalRequired: true, requestId: 'mcp' };
    if (command === 'provider_gui_owner') {
        if (!backend.ownerRead) throw new Error('STORE_NOT_READY');
        return { target: backend.epoch, owner: backend.owner, holds: backend.holds, account: backend.account };
    }
    if (command === 'prepare_ai_tool_approval') return backend.approval;
    if (command === 'grant_ai_tool_approval') return backend.grant();
    if (command === 'chat_history_get_session') return backend.session;
    if (command === 'validate_tool_args') return { valid: true, errors: [], warnings: [] };
    if (command === 'ai_chat') {
        const next = backend.answers.shift() ?? { content: 'done', model: 'm' };
        return typeof next === 'function' ? next(args?.request) : next;
    }
    if (command === 'ai_chat_stream') {
        backend.stream.forEach(payload => backend.listener?.({ payload }));
        if (backend.streamError) throw backend.streamError;
        return undefined;
    }
    if (command === 'execute_ai_tool') return backend.tool(args ?? {});
    if (command === 'ai_delegate_local') return backend.delegate();
    return undefined;
}) }));
vi.mock('../../i18n', () => {
    const t = (key: string) => key;
    return { useTranslation: () => t, useI18n: () => ({ t }) };
});
vi.mock('../../hooks/useTauriListener', () => ({ createTauriListener: (name: string, listener: typeof backend.listener) => {
    if (name.startsWith('ai-stream-')) backend.listener = listener;
    return () => {};
}, useTauriListener: () => {} }));
vi.mock('./useAIChatConversations', () => ({ useAIChatConversations: () => conversations }));
vi.mock('./useAIChatImages', () => ({ useAIChatImages: () => ({
    attachedImages: [], handleImagePick: vi.fn(), handlePaste: vi.fn(), removeImage: vi.fn(), clearImages: vi.fn(),
}) }));
vi.mock('./useAgentMemory', () => ({ useAgentMemory: () => ({ memory: '', searchMemory: async () => '', refreshMemory: vi.fn() }) }));
vi.mock('./useKeyboardShortcuts', () => ({ useKeyboardShortcuts: () => {}, getDefaultShortcuts: () => ({}) }));
vi.mock('./aiChatMcp', async original => ({
    ...await original<typeof import('./aiChatMcp')>(),
    mcpSnapshotLoader: (_: unknown, apply: typeof mcp.offer) => { mcp.offer = apply; return { load: vi.fn(), reset: mcp.reset, stop: vi.fn() }; },
    notifyMcpServersChanged: vi.fn(),
}));
// The retry itself, without the seconds it waits between two tries.
vi.mock('./aiChatUtils', async original => {
    const actual = await original<typeof import('./aiChatUtils')>();
    return { ...actual, withRetry: (run: () => Promise<unknown>, attempts?: number) => actual.withRetry(run, attempts, 0) };
});
vi.mock('../AISettings', () => ({ AISettingsPanel: () => null }));
vi.mock('./AIChatHeader', () => ({ AIChatHeader: () => null }));
vi.mock('./ChatSearchOverlay', () => ({ ChatSearchOverlay: () => null }));
vi.mock('./ChatHistoryManager', () => ({ ChatHistoryManager: () => null }));
vi.mock('./PromptTemplateSelector', () => ({ default: () => null }));
vi.mock('./TokenBudgetIndicator', () => ({ TokenBudgetIndicator: () => null }));

const sent = (command: string) => backend.calls.filter(call => call.command === command);
const asksFor = (name: string, args: Record<string, unknown>) =>
    ({ content: '', model: 'm', tool_calls: [{ id: `call-${name}`, name, arguments: args }] });
const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
let fixtures = 0;
let root: Root;
let host: HTMLDivElement;
const render = () => act(async () => root.render(h(AIChat, {})));
async function send(text: string) {
    const input = host.querySelector('textarea')!;
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(input, text);
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => { input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); });
    await settle();
}

beforeEach(async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => window.setTimeout(callback, 0));
    vi.stubGlobal('cancelAnimationFrame', (id: number) => window.clearTimeout(id));
    Element.prototype.scrollIntoView = () => {};
    localStorage.clear();
    const settings = getDefaultAISettings();
    // Its own provider: the messages of a minute are counted for each.
    const provider = `p${++fixtures}`;
    settings.providers = [{ id: provider, name: 'Fixture Provider', type: 'custom', baseUrl: 'http://127.0.0.1:1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    settings.models = [{ id: 'm', providerId: provider, name: 'fixture-model', displayName: 'Fixture', isEnabled: true, isDefault: true,
        maxTokens: 4096, supportsStreaming: false, supportsTools: true, supportsVision: false }];
    Object.assign(backend, { calls: [], epoch: 4, owner: '1:1', account: '1:1', holds: true, ownerRead: true, answers: [], stream: [], approval: { approvalRequired: false }, grant: () => new Promise(() => {}), settings: JSON.stringify(settings), settingsRead: undefined, tool: async () => ({ success: true }) });
    chat.said = [];
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
    await render();
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    vi.unstubAllGlobals();
});

/** What the model was sent by the last call. */
const seen = () => JSON.stringify(sent('ai_chat').slice(-1)[0]?.args);
const listed = () => sent('execute_ai_tool').filter(call => call.args?.toolName === 'remote_list');

describe('a tool that fails', () => {
    it('reaches the model with its own error, without the credentials in it', async () => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = async () => { throw 'Permission denied on /private/a, password=FIXTUREWORD'; };
        await send('list');
        expect(sent('ai_chat')).toHaveLength(2);
        expect(seen()).toContain('Permission denied on /private/a');
        expect(seen()).not.toContain('was not approved');
        expect(seen()).not.toContain('FIXTUREWORD');
        // The chat goes to the model again with the next message.
        expect(JSON.stringify(chat.said)).toContain('Permission denied on /private/a');
        expect(JSON.stringify(chat.said)).not.toContain('FIXTUREWORD');
    });

    it('gives its error after the retries too', async () => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = async () => { throw 'HTTP 503 from the server'; };
        await send('list');
        expect(seen()).toContain('HTTP 503 from the server');
        // The first call and the three tries.
        expect(listed()).toHaveLength(4);
    });

    it('is run again until it works', async () => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = async () => { if (listed().length < 3) throw 'HTTP 503 from the server'; return { success: true, entries: [] }; };
        await send('list');
        expect(listed()).toHaveLength(3);
        expect(seen()).not.toContain('HTTP 503 from the server');
    });

    it.each([
        ['an error', async () => { throw '530 Login incorrect: FIXTUREWORD'; }],
        ['a result', async () => ({ success: false, message: '530 Login incorrect: FIXTUREWORD' })],
    ])('says nothing of what the server wrote when it refused the sign-in, as %s', async (_, tool) => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = tool;
        await send('list');
        expect(seen()).toContain('refused the sign-in');
        expect(seen()).not.toContain('FIXTUREWORD');
        expect(JSON.stringify(chat.said)).not.toContain('FIXTUREWORD');
    });

    it('is told apart from one the user denied', async () => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.approval = { approvalRequired: true, requestId: 'req', allowSessionGrant: true };
        backend.grant = async () => ({ approved: false });
        await send('list');
        expect(sent('execute_ai_tool').filter(call => call.args?.toolName === 'remote_list')).toHaveLength(0);
        expect(seen()).toContain('The user denied this tool call. Do not try it again');
    });
});

describe('the circuit breaker', () => {
    const steps = (count: number) => Array.from({ length: count }, (_, i) => asksFor('remote_list', { path: `/${i}` }));
    const tripped = () => chat.said.some(message => message.content.startsWith('Circuit breaker triggered'));

    it('does not trip on good results that contain the word error', async () => {
        backend.answers = steps(4);
        backend.tool = async () => ({ success: true, entries: [{ name: 'error.log', is_dir: false }, { name: 'failed', is_dir: true }] });
        await send('list');
        expect(tripped()).toBe(false);
        expect(sent('ai_chat')).toHaveLength(5);
    });

    it.each([
        ['throw', async () => { throw 'Permission denied'; }],
        ['say so in their result', async () => ({ success: false, message: 'locked' })],
    ])('still trips on three steps in a row that %s', async (_, tool) => {
        backend.answers = steps(6);
        backend.tool = tool;
        await send('list');
        expect(tripped()).toBe(true);
        expect(sent('ai_chat').length).toBeLessThan(6);
    });

    it('does not count a new try the user denied', async () => {
        backend.answers = steps(4);
        // Each step is approved, fails for a moment, and its new try is denied.
        let asked = 0;
        backend.approval = { approvalRequired: true, requestId: 'req', allowSessionGrant: true };
        backend.grant = async () => (asked++ % 2 === 0 ? { approved: true, grantId: 'grant' } : { approved: false });
        backend.tool = async () => { throw 'Connection timeout'; };
        await send('list');
        expect(listed(), 'setup: each step ran once').toHaveLength(4);
        expect(seen()).toContain('The user denied this tool call. Do not try it again');
        expect(tripped()).toBe(false);
        expect(sent('ai_chat')).toHaveLength(5);
    });

    it('does not count what the user denied', async () => {
        backend.answers = steps(4);
        backend.approval = { approvalRequired: true, requestId: 'req', allowSessionGrant: true };
        backend.grant = async () => ({ approved: false });
        await send('list');
        expect(tripped()).toBe(false);
        expect(sent('ai_chat')).toHaveLength(5);
    });
});

describe('the Max Tokens of a request', () => {
    const asked = () => sent('ai_chat').map(call => (call.args?.request as { max_tokens?: number }).max_tokens);
    /** The model as saved, on a provider of its own type. */
    const use = (provider: { type: string; baseUrl: string }, model: Record<string, unknown>) => {
        const settings = JSON.parse(backend.settings);
        Object.assign(settings.providers[0], provider);
        Object.assign(settings.models[0], model);
        backend.settings = JSON.stringify(settings);
    };
    const claude = { type: 'anthropic', baseUrl: 'https://api.anthropic.com/v1' };

    it('is the one of the model, at every step', async () => {
        use(claude, { name: 'claude-haiku-4-5-20251001', maxTokens: 16000 });
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        await send('list');
        expect(asked()).toEqual([16000, 16000]);
    });

    it('is the general setting where the model has none of its own', async () => {
        use({ type: 'openrouter', baseUrl: 'https://openrouter.ai/api/v1' }, { name: 'vendor/model', maxTokens: 4096 });
        const settings = JSON.parse(backend.settings);
        settings.advancedSettings.maxTokens = 12000;
        backend.settings = JSON.stringify(settings);
        await send('hello');
        expect(asked()).toEqual([12000]);
    });

    it('leaves room for what the tools answered', async () => {
        use(claude, { name: 'claude-not-in-the-catalog', maxTokens: 100_000, maxContextTokens: 200_000 });
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = async () => ({ success: true, entries: Array.from({ length: 4000 }, (_, i) => ({ name: `${'x'.repeat(100)}${i}`, is_dir: true })) });
        await send('read');
        const [first, second] = asked();
        expect(first).toBeGreaterThan(50_000);
        expect(second).toBeLessThan(first!);
        expect(second).toBeGreaterThanOrEqual(1024);
    });

    it('does not cut a custom provider reply to the catalog context of its model name', async () => {
        use({ type: 'custom', baseUrl: 'http://127.0.0.1:11434/v1' }, { name: 'qwen-max', maxTokens: 60_000, maxContextTokens: 32_768 });
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        await send('read');
        expect(asked()).toEqual([60_000, 60_000]);
    });

    it('still cuts a custom provider reply to a context different from the catalog', async () => {
        use({ type: 'custom', baseUrl: 'http://127.0.0.1:11434/v1' }, { name: 'qwen-max', maxTokens: 60_000, maxContextTokens: 4000 });
        await send('hello');
        expect(asked()[0]).toBeLessThan(60_000);
        expect(asked()[0]).toBeGreaterThanOrEqual(1024);
    });
});

describe.each([
    ['a local model', 'ollama'],
    ['an OpenAI-compatible provider', 'custom'],
    ['an older Claude model', 'anthropic'],
])('the calls of %s', (_, type) => {
    const edits = ['/a', '/b'].map(path => ({ id: `ollama_remote_edit_${path}`, name: 'remote_edit', arguments: { path, find: 'x', replace: 'y' } }));
    /** An answer as the backend gives it, with its turn. */
    const answer = (calls: typeof edits | ReturnType<typeof asksFor>['tool_calls']) => (request: Record<string, unknown>) => ({
        content: '', model: 'm', tool_calls: calls,
        native_turn: { provider: type, model: request.model, endpoint: request.base_url, scope: request.turn_scope, transport: type === 'anthropic' ? 'anthropic' : 'chat', payload: { role: 'assistant', content: '', thinking: 'both files', tool_calls: calls } },
    });
    const messages = () => (sent('ai_chat').slice(-1)[0].args!.request as { messages: Array<Record<string, unknown>> }).messages;
    const press = async (label: string) => {
        const button = [...host.querySelectorAll('button')].find(item => (item.getAttribute('aria-label') ?? item.textContent)?.includes(label));
        if (!button) throw new Error(`no button ${label}: ${host.innerHTML}`);
        await act(async () => button.click());
        await settle();
    };
    beforeEach(() => {
        const settings = JSON.parse(backend.settings);
        settings.providers[0].type = type;
        backend.settings = JSON.stringify(settings);
        backend.tool = async args => ({ success: true, original: 'x', modified: 'y', message: `edited ${(args.args as { path?: string }).path}` });
    });

    it.each([
        ['together', ['ai.toolApproval.allowAllCalls']],
        ['one by one', ['ai.toolApproval.approveThis', 'ai.toolApproval.allow']],
    ])('approved %s go back to it each with its result, and its reasoning', async (_, buttons) => {
        backend.answers = [answer(asksFor('tool_search', { query: 'remote_edit' }).tool_calls), answer(edits)];
        await send('edit');
        for (const button of buttons) await press(button);
        const results = messages().filter(message => message.role === 'tool').slice(-2);
        expect(results.map(result => result.tool_call_id)).toEqual(edits.map(call => call.id));
        expect(results[0].content).toContain('edited /a');
        expect(results[1].content).toContain('edited /b');
        expect(JSON.stringify(messages().slice(-3)[0].native_turn)).toContain('both files');
    });

    it('leave none without a result in the next question, when the user refused one', async () => {
        backend.answers = [answer(asksFor('tool_search', { query: 'remote_edit' }).tool_calls), answer(edits)];
        await send('edit');
        await press('ai.toolApproval.approveThis');
        const asked = sent('ai_chat').length;
        await press('ai.toolApproval.reject');
        expect(sent('execute_ai_tool').filter(call => call.args?.toolName === 'remote_edit')).toHaveLength(1);
        expect(sent('ai_chat'), 'a refusal ends the turn').toHaveLength(asked);
        await send('and now?');
        expect(sent('ai_chat')).toHaveLength(asked + 1);
        expect(messages().some(message => message.tool_calls_echo || message.role === 'tool')).toBe(false);
    });

    describe('while an approved one runs', () => {
        const labels = () => [...host.querySelectorAll('button')].map(item => item.getAttribute('aria-label') ?? '').filter(label => label.startsWith('ai.toolApproval.'));
        const besideTheSpinner = () => host.querySelector<HTMLButtonElement>('button.ml-1[title="ai.stopGeneration"]');
        const cancelled = () => chat.said.filter(message => message.content.includes('cancelled')) as Array<{ content: string; refusedTools?: string[] }>;
        const edited = () => sent('execute_ai_tool').filter(call => call.args?.toolName === 'remote_edit');
        let finish: () => void;
        const ask = async (calls: typeof edits, query = 'remote_edit') => {
            backend.answers = [answer(asksFor('tool_search', { query }).tool_calls), answer(calls)];
            await send('edit');
            backend.tool = () => new Promise(resolve => { finish = () => resolve({ success: true, message: 'edited' }); });
        };
        const end = async () => { await act(async () => finish()); await settle(); };

        it('a call alone can be neither refused nor approved again', async () => {
            await ask(edits.slice(0, 1));
            expect(labels(), 'setup: it is asked').toContain('ai.toolApproval.rejectExecution');
            await press('ai.toolApproval.allow');
            expect(edited(), 'setup: it runs').toHaveLength(1);
            expect(labels()).toEqual([]);
            expect(besideTheSpinner(), 'it can still be stopped').not.toBeNull();
            await end();
            expect(cancelled()).toEqual([]);
            expect(messages().slice(-1)[0].content).toContain('edited');
        });

        it('the others of its group wait for it, and are then asked', async () => {
            await ask(edits);
            await press('ai.toolApproval.approveThis');
            expect(edited(), 'setup: one runs').toHaveLength(1);
            expect(labels().filter(label => /approve|allow|reject/i.test(label))).toEqual([]);
            expect(host.textContent!.split('ai.batch.running'), 'only that one is shown as running').toHaveLength(2);
            expect(besideTheSpinner(), 'it can still be stopped').not.toBeNull();
            await end();
            await press('ai.toolApproval.rejectExecution');
            expect(edited()).toHaveLength(1);
            expect(cancelled().map(message => message.refusedTools)).toEqual([['remote_edit']]);
        });

        it('a group approved together cannot be refused', async () => {
            await ask(edits);
            await press('ai.toolApproval.allowAllCalls');
            expect(edited().length, 'setup: it runs').toBeGreaterThan(0);
            expect(labels().filter(label => /approve|allow|reject/i.test(label))).toEqual([]);
        });

        const stopped = () => (chat.said as unknown as Message[]).filter(message => message.stoppedTools);
        const outcomes = () => stopped().map(message => message.stoppedTools!.map(({ name, outcome }) => [name, outcome]));
        const stop = () => act(async () => besideTheSpinner()!.click());

        it('Stop says that it had started, then how it ended', async () => {
            await ask(edits);
            await press('ai.toolApproval.approveThis');
            const before = chat.said.length;
            await stop();
            expect(outcomes(), 'only the one that ran').toEqual([[['remote_edit', 'unknown']]]);
            expect(stopped()[0].content).toBe('ai.stoppedTool.unknown');
            await end();
            expect(outcomes()).toEqual([[['remote_edit', 'finished']]]);
            expect(stopped()[0].content).toBe('ai.stoppedTool.finished');
            expect(chat.said, 'its result is not shown as one of the turn').toHaveLength(before + 1);
        });

        it.each([
            ['threw', async () => { throw 'Permission denied'; }],
            ['reported a failure', async () => ({ success: false, message: 'no' })],
            ['was refused for another connection', async () => { throw 'CONNECTION_CHANGED: the connection changed'; }],
        ])('Stop says so when it then %s', async (_, last) => {
            await ask(edits.slice(0, 1));
            let go = () => {};
            backend.tool = async () => { await new Promise<void>(resolve => { go = resolve; }); return last(); };
            await press('ai.toolApproval.allow');
            await stop();
            await act(async () => go());
            await settle();
            expect(outcomes()).toEqual([[['remote_edit', 'failed']]]);
        });

        // Stop makes the backend answer at once, while a step under way goes on.
        it('Stop does not call it an error when the app only stopped waiting', async () => {
            const answer = 'Tool cancelled: the turn was stopped';
            await ask(edits.slice(0, 1));
            let go = () => {};
            backend.tool = async () => { await new Promise<void>(resolve => { go = resolve; }); throw answer; };
            await press('ai.toolApproval.allow');
            await stop();
            await act(async () => go());
            await settle();
            expect(outcomes()).toEqual([[['remote_edit', 'unknown']]]);
            expect(stopped()[0].content).toBe('ai.stoppedTool.unknown');
        });

        it.each([
            ['only the wait ended', 'MCP_TOOL_CANCELLED', 'unknown'],
            ['the server failed', 'MCP_SERVER_FAILED', 'failed'],
        ])('Stop says of the tool of an MCP server what is known when %s', async (_, code, outcome) => {
            const server = { id: 'srv', transport: 'stdio', revision: 'rev-1', enabled: true, tools: [{ name: 'slow_fetch', description: 'slow fetch', enabled: true,
                schemaRevision: 'a'.repeat(64), inputSchema: { type: 'object', properties: {} } }] };
            await act(async () => mcp.offer([server]));
            const { name } = buildToolRegistry([], [], [server] as never).find(entry => entry.source.kind === 'mcp')!.tool;
            await ask([{ id: 'mcp', name, arguments: {} }] as never, name);
            backend.grant = async () => ({ approved: true, grantId: 'grant' });
            let go = () => {};
            backend.tool = async () => { await new Promise<void>(resolve => { go = resolve; }); throw code; };
            await press('ai.toolApproval.confirmDangerous');
            await settle();
            expect(sent('mcp_client_tool_call'), 'setup: it runs').toHaveLength(1);
            await stop();
            await act(async () => go());
            await settle();
            expect(outcomes()).toEqual([[[name, outcome]]]);
        });

        it('Stop says it of the tool of a plugin too', async () => {
            const name = buildToolRegistry(plugins as never, []).find(entry => entry.source.kind === 'plugin')!.tool.name;
            await ask([{ id: 'plug', name, arguments: {} }] as never, name);
            await press('ai.toolApproval.allow');
            expect(sent('execute_plugin_tool'), 'setup: it runs').toHaveLength(1);
            await stop();
            expect(outcomes()).toEqual([[[name, 'unknown']]]);
            await end();
            expect(outcomes()).toEqual([[[name, 'finished']]]);
        });

        it('Stop names no tool that still waits for its approval window', async () => {
            await ask(edits.slice(0, 1));
            backend.approval = { approvalRequired: true, requestId: 'req' };
            let answerWindow = (_: unknown) => {};
            backend.grant = () => new Promise(resolve => { answerWindow = resolve; });
            await press('ai.toolApproval.allow');
            expect(sent('grant_ai_tool_approval'), 'setup: the window is open').toHaveLength(1);
            await stop();
            await act(async () => answerWindow({ approved: true, grantId: 'grant' }));
            await settle();
            expect(edited(), 'approved too late, it does not run').toEqual([]);
            expect(stopped()).toEqual([]);
        });

        it('says nothing of one that ended before Stop', async () => {
            await ask(edits);
            await press('ai.toolApproval.approveThis');
            await end();
            await press('ai.toolApproval.rejectExecution');
            await act(async () => root.unmount());
            expect(edited(), 'setup: it ran').toHaveLength(1);
            expect(stopped()).toEqual([]);
        });

        it('is named in the chat that is saved as the panel closes', async () => {
            await ask(edits);
            await press('ai.toolApproval.approveThis');
            conversations.messagesRef.current = [];
            conversations.persistConversation.mockClear();
            await act(async () => root.unmount());
            const saved = conversations.persistConversation.mock.calls.slice(-1)[0]?.[0] as Message[] | undefined;
            conversations.messagesRef.current = [];
            expect(saved?.map(message => message.stoppedTools?.map(tool => tool.name))).toEqual([['remote_edit']]);
        });

        it('Stop takes its panel away with the turn', async () => {
            await ask(edits);
            await press('ai.toolApproval.approveThis');
            await act(async () => besideTheSpinner()!.click());
            await end();
            expect(host.textContent).not.toContain('ai.batch.pendingApprovalCount');
            expect(edited()).toHaveLength(1);
            expect(labels()).toEqual([]);
        });
    });

    it('are the only ones that run once there is one', async () => {
        const written = 'TOOL: remote_list\nARGS: {"path": "/written"}';
        backend.answers = [{ content: written, model: 'm' }];
        await send('list');
        expect(listed(), 'setup: a call written as text runs').toHaveLength(1);
        backend.answers = [answer(asksFor('remote_list', { path: '/real' }).tool_calls), { content: written.replace('/written', '/again'), model: 'm' }];
        await send('list again');
        expect(listed().map(call => (call.args?.args as { path: string }).path)).toEqual(['/written', '/real']);
    });
});

describe('the thinking time of a streamed answer', () => {
    const reply = () => chat.said.slice(-1)[0] as unknown as { content: string; thinking?: string; thinkingDuration?: number };
    beforeEach(() => {
        const settings = JSON.parse(backend.settings);
        settings.models[0].supportsStreaming = true;
        backend.settings = JSON.stringify(settings);
    });

    it.each([
        ['the provider says so', [{ content: '', thinking: 'hm' }, { content: '', thinking_done: true }, { content: 'hi' }, { content: '', done: true }]],
        ['the answer begins', [{ content: '', thinking: 'hm' }, { content: 'hi' }, { content: '', done: true }]],
        ['the stream ends', [{ content: '', thinking: 'hm' }, { content: '', done: true }]],
    ])('ends when %s', async (_, chunks) => {
        backend.stream = chunks;
        await send('think');
        expect(reply().thinking).toBe('hm');
        expect(reply().thinkingDuration).toBe(0);
    });

    it('is not invented for a provider that closes a thinking it never showed', async () => {
        backend.stream = [{ content: '', thinking_done: true }, { content: 'hi' }, { content: '', done: true }];
        await send('think');
        expect(reply().content).toBe('hi');
        expect(reply().thinkingDuration).toBeUndefined();
    });
});

describe('a streamed answer that breaks off', () => {
    const CUT = 'The connection closed before the reply was complete';
    const SAID = `**Error**: ${CUT}\n\nai.errorNetwork`;
    const last = { content: `Error: ${CUT}`, done: true };
    beforeEach(() => {
        const settings = JSON.parse(backend.settings);
        settings.models[0].supportsStreaming = true;
        backend.settings = JSON.stringify(settings);
        backend.streamError = CUT;
    });
    afterEach(() => { backend.streamError = undefined; });

    it.each([
        ['with the text that had arrived', [{ content: 'half ' }, { content: 'a reply' }, last], `half a reply\n\n${SAID}`],
        ['when only the thinking had arrived', [{ content: '', thinking: 'hm' }, last], SAID],
        ['when the command fails before its last chunk is read', [{ content: 'half' }], `half\n\n${SAID}`],
        ['and does not run the call it was writing', [{ content: 'half' }, { ...last, tool_calls: [{ id: 'c', name: 'remote_list', arguments: '{"path": "/a' }] }], `half\n\n${SAID}`],
    ])('says so once, %s', async (_, chunks, shown) => {
        backend.stream = chunks;
        await send('talk');
        expect(chat.said.slice(-1)[0].content).toBe(shown);
        expect(sent('ai_chat_stream')).toHaveLength(1);
        expect(sent('execute_ai_tool').filter(call => call.args?.toolName !== 'rag_index')).toHaveLength(0);
    });
});

describe('the second model of a route', () => {
    const DOWN = 'HTTP 503 Service Unavailable';
    const last = { content: `Error: ${DOWN}`, done: true };
    beforeEach(async () => {
        const settings = JSON.parse(backend.settings);
        settings.models[0].supportsStreaming = true;
        settings.models.push({ ...settings.models[0], id: 'second', name: 'second-model', displayName: 'Second', isDefault: false, supportsStreaming: false });
        settings.autoRouting = { enabled: true, rules: [{ taskType: 'general', preferredModelId: 'm', fallbackModelId: 'second' }] };
        backend.settings = JSON.stringify(settings);
        backend.streamError = DOWN;
        // The route answers only when no model is picked: the page picks one, and Auto drops it.
        const click = (label: string) => act(async () => [...host.querySelectorAll('button')].find(button => button.textContent!.includes(label))!.click());
        await click('Fixture');
        await settle();
        await click('ai.autoSmartRouting');
    });
    afterEach(() => { backend.streamError = undefined; });

    it.each([
        ['answers when only the error had arrived', [last], 1],
        ['answers when the thinking had arrived too', [{ content: '', thinking: 'hm' }, last], 1],
        ['stays out of an answer already begun', [{ content: 'half' }, last], 0],
    ])('%s', async (_, chunks, answers) => {
        backend.stream = chunks;
        await send('talk');
        expect(sent('ai_chat_stream')).toHaveLength(1);
        expect(sent('ai_chat')).toHaveLength(answers);
    });
});

describe('the token count of a reply', () => {
    const counted = () => (chat.said.slice(-1)[0] as unknown as { tokenInfo?: { totalTokens?: number } }).tokenInfo?.totalTokens;
    const step = (path: string, input_tokens: number) => ({ ...asksFor('remote_list', { path }), input_tokens, output_tokens: 10 });

    it('is the one of the whole turn, and starts again with the next', async () => {
        backend.answers = [step('/a', 100), step('/b', 200), { content: 'done', model: 'm', input_tokens: 300, output_tokens: 10 }];
        await send('list');
        expect(chat.said.slice(-1)[0].content).toBe('done');
        expect(counted()).toBe(630);
        backend.answers = [{ content: 'again', model: 'm', input_tokens: 50, output_tokens: 5 }];
        await send('and now');
        expect(counted()).toBe(55);
    });
});

describe('the output of a tool', () => {
    it('is named as such when it stands in for an answer, and is still folded when the chat is opened again', async () => {
        const repeated = { ...asksFor('remote_list', { path: '/a' }), input_tokens: 100, output_tokens: 10 };
        backend.answers = [repeated, repeated];
        backend.tool = async () => ({ success: true, entries: Array.from({ length: 60 }, (_, n) => ({ name: `only-${n}.txt`, is_dir: false })) });
        await send('list');
        const shown = chat.said.slice(-1)[0] as unknown as Message;
        expect(shown.content).toContain('only-1.txt');
        expect(shown.content.length, 'setup: long enough to fold').toBeGreaterThan(500);
        expect(shown.toolName).toBe('remote_list');
        expect(shown.modelInfo).toBeUndefined();
        expect(shown.tokenInfo?.totalTokens).toBe(220);

        // What the history keeps of it, read back and shown.
        await saveMessage('s', { ...shown, timestamp: shown.timestamp.toISOString() });
        backend.session = { session: { id: 's', title: 's', created_at: 0, updated_at: 0 }, branches: [], messages: [sent('chat_history_save_message')[0].args!.message] };
        const opened = (await loadSession('s'))!.messages.map(message => ({ ...message, timestamp: new Date(message.timestamp) }));
        expect(opened[0].tokenInfo?.totalTokens).toBe(220);
        const before = conversations.messages;
        conversations.messages = opened;
        await render();
        conversations.messages = before;
        expect(host.textContent).toContain('only-1.txt');
        expect(host.textContent).toContain('ai.showMore');
    });

    it('is said to be real when the next message sends it again as text', async () => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = async () => ({ success: true, entries: [{ name: 'only.txt', is_dir: false }] });
        const before = conversations.messages;
        conversations.messages = [];
        await render();
        await send('list');
        expect(seen()).not.toContain('Earlier turns are replayed as plain text');
        conversations.messages = chat.said.map(message => ({ timestamp: new Date(), ...message })) as typeof before;
        await render();
        await send('and now?');
        conversations.messages = before;
        const { messages } = sent('ai_chat').slice(-1)[0].args!.request as { messages: Array<{ role: string; content: string }> };
        expect(messages[0].content).toContain('AeroFTP ran that tool and its output is real');
        expect(messages.some(message => message.role === 'assistant' && message.content.includes('only.txt'))).toBe(true);
    });

    /** The chat so far, sent again with a new question. */
    const askAgain = async () => {
        const before = conversations.messages;
        conversations.messages = chat.said.map(message => ({ timestamp: new Date(), ...message })) as typeof before;
        await render();
        await send('and now?');
        conversations.messages = before;
        const { messages } = sent('ai_chat').slice(-1)[0].args!.request as { messages: Array<{ role: string; content: string }> };
        return messages.slice(1).map(message => message.content);
    };
    const edits = ['/a', '/b', '/c'].map(path => ({ id: `edit-${path}`, name: 'remote_edit', arguments: { path, find: 'x', replace: 'y' } }));
    const refusals = (texts: string[]) => texts.join('\n').split('\n').filter(line => line === '[AeroFTP: the user refused the tool remote_edit, so it did not run]');
    const click = async (label: string) => {
        const button = [...host.querySelectorAll('button')].find(one => (one.getAttribute('aria-label') ?? one.textContent)?.includes(label));
        expect(button, label).toBeDefined();
        await act(async () => button!.click());
        await settle();
    };

    it.each([
        ['the last one left', 2, 'ai.toolApproval.rejectExecution', 1],
        ['all those left', 3, 'ai.toolApproval.rejectAllCalls', 2],
    ])('is told from a refusal when the next message sends both, refusing %s', async (_, count, button, refused) => {
        backend.answers = [asksFor('tool_search', { query: 'remote_edit' }), { content: '', model: 'm', tool_calls: edits.slice(0, count) }];
        backend.tool = async args => (args.toolName === 'remote_edit' ? { success: true, original: 'x', modified: 'y', message: 'only edited' } : { success: true, original: 'x', modified: 'y' });
        await send('edit');
        await click('ai.toolApproval.approveThis');
        await click(button);
        const window = await askAgain();
        const result = window.filter(text => text.includes('only edited'));
        expect(result).toHaveLength(1);
        expect(result[0]).toMatch(/^\[AeroFTP: result of the tool remote_edit\]\n/);
        expect(refusals(window)).toHaveLength(refused);
        expect(JSON.stringify(chat.said), 'only the model reads the note').not.toContain('[AeroFTP:');
    });

    it.each([
        ['the approval window', []],
        ['the approval window of a new try', [{ approved: true, grantId: 'grant' }]],
    ])('is told from a refusal in %s', async (_, grants) => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.approval = { approvalRequired: true, requestId: 'req', allowSessionGrant: true };
        const given: unknown[] = [...grants];
        backend.grant = async () => given.shift() ?? { approved: false };
        backend.tool = async () => { throw 'HTTP 503 from the server'; };
        await send('list');
        const window = await askAgain();
        expect(listed(), 'setup: the tries that were allowed').toHaveLength(grants.length);
        expect(window.filter(text => text.startsWith('[AeroFTP: the user refused the tool remote_list, so it did not run]\n'))).toHaveLength(1);
        expect(window.join('\n')).not.toContain('result of the tool remote_list');
    });

    const named = () => chat.said.map(message => (message as { toolName?: string }).toolName).filter(Boolean);

    it.each([
        ['it failed', async () => { throw 'Permission denied on /a'; }],
        ['it reported a failure', async () => ({ success: false, message: 'no such folder' })],
        ['a retry went well', (() => { let tries = 0; return async () => { if (tries++ === 0) throw 'Connection timeout'; return { success: true }; }; })()],
    ])('carries the name of the tool when %s', async (_, tool) => {
        backend.answers = [asksFor('remote_list', { path: '/a' })];
        backend.tool = tool;
        await send('list');
        expect(named()).toEqual(['remote_list']);
    });
});
