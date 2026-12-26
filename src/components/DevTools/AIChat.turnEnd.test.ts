// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h, Fragment, useLayoutEffect } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AIChat } from './AIChat';
import { accountHistory, createAccountHistory } from './aiChatTurnTarget';
import { getDefaultAISettings } from '../../types/ai';

type Call = { command: string; args?: Record<string, unknown> };
const backend = vi.hoisted(() => ({
    calls: [] as Call[], epoch: 4, owner: '1:1', account: '1:1', holds: true, ownerRead: true, answers: [] as unknown[], settings: '', settingsRead: undefined as Promise<void> | undefined, approval: { approvalRequired: false } as Record<string, unknown>,
    grant: (): Promise<unknown> => new Promise(() => {}),
    tool: (async () => ({ success: true })) as (args: Record<string, unknown>) => Promise<unknown>,
    delegate: (async () => undefined) as () => Promise<unknown>,
}));
const mcp = vi.hoisted(() => ({ reset: vi.fn() }));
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
    if (command === 'list_plugins') return [];
    if (command === 'provider_gui_owner') {
        if (!backend.ownerRead) throw new Error('STORE_NOT_READY');
        return { target: backend.epoch, owner: backend.owner, holds: backend.holds, account: backend.account };
    }
    if (command === 'prepare_ai_tool_approval') return backend.approval;
    if (command === 'grant_ai_tool_approval') return backend.grant();
    if (command === 'validate_tool_args') return { valid: true, errors: [], warnings: [] };
    if (command === 'ai_chat') return backend.answers.shift() ?? { content: 'done', model: 'm' };
    if (command === 'execute_ai_tool') return backend.tool(args ?? {});
    if (command === 'ai_delegate_local') return backend.delegate();
    return undefined;
}) }));
vi.mock('../../i18n', () => {
    const t = (key: string) => key;
    return { useTranslation: () => t, useI18n: () => ({ t }) };
});
vi.mock('../../hooks/useTauriListener', () => ({ createTauriListener: () => () => {}, useTauriListener: () => {} }));
vi.mock('./useAIChatConversations', () => ({ useAIChatConversations: () => conversations }));
vi.mock('./useAIChatImages', () => ({ useAIChatImages: () => ({
    attachedImages: [], handleImagePick: vi.fn(), handlePaste: vi.fn(), removeImage: vi.fn(), clearImages: vi.fn(),
}) }));
vi.mock('./useAgentMemory', () => ({ useAgentMemory: () => ({ memory: '', searchMemory: async () => '', refreshMemory: vi.fn() }) }));
vi.mock('./useKeyboardShortcuts', () => ({ useKeyboardShortcuts: () => {}, getDefaultShortcuts: () => ({}) }));
vi.mock('./aiChatMcp', () => ({
    MCP_SERVERS_CHANGED: 'mcp-servers-changed', mcpSnapshotLoader: () => ({ load: vi.fn(), reset: mcp.reset, stop: vi.fn() }),
    notifyMcpServersChanged: vi.fn(), runMcpTool: vi.fn(),
}));
vi.mock('../AISettings', () => ({ AISettingsPanel: () => null }));
vi.mock('./AIChatHeader', () => ({ AIChatHeader: () => null }));
vi.mock('./ChatSearchOverlay', () => ({ ChatSearchOverlay: () => null }));
vi.mock('./ChatHistoryManager', () => ({ ChatHistoryManager: () => null }));
vi.mock('./PromptTemplateSelector', () => ({ default: () => null }));
vi.mock('./TokenBudgetIndicator', () => ({ TokenBudgetIndicator: () => null }));

const STOPPED = 'ai.turnStoppedByConnection';
const sent = (command: string) => backend.calls.filter(call => call.command === command);
const tools = () => sent('execute_ai_tool').filter(call => call.args?.toolName !== 'rag_index');
const notices = () => chat.said.filter(message => message.content === STOPPED).length;
const asksFor = (name: string, args: Record<string, unknown>) =>
    ({ content: '', model: 'm', tool_calls: [{ id: `call-${name}`, name, arguments: args }] });
const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
const accountChanged = (changed: boolean) => act(async () => {
    window.dispatchEvent(new CustomEvent('aeroftp-profiles-changed', { detail: { accountChanged: changed } }));
});

let status = '';
let fixtures = 0;
const onStatus = (event: Event) => { status = (event as CustomEvent<string>).detail; };
let root: Root;
let host: HTMLDivElement;
const render = (appLocked: boolean, localPath?: string) => act(async () => root.render(h(AIChat, { appLocked, localPath })));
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
    Object.assign(backend, { calls: [], epoch: 4, owner: '1:1', account: '1:1', holds: true, ownerRead: true, answers: [], approval: { approvalRequired: false }, grant: () => new Promise(() => {}), settings: JSON.stringify(settings), settingsRead: undefined, tool: async () => ({ success: true }) });
    chat.said = [];
    window.addEventListener('ai-status-changed', onStatus);
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
    await render(false);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    window.removeEventListener('ai-status-changed', onStatus);
    vi.unstubAllGlobals();
});

it('sends every call with the connection open when the message was sent', async () => {
    backend.answers = [asksFor('remote_list', { path: '/a' }), asksFor('remote_list', { path: '/b' })];
    backend.tool = async () => { backend.epoch = 9; return { success: true }; };
    await send('list');
    expect(tools().map(call => call.args?.expectedGuiTarget)).toEqual([4, 4]);
    expect(sent('prepare_ai_tool_approval').map(call => call.args?.expectedGuiTarget)).toEqual([4, 4]);
});

it('sends every call with the account in use when the message was sent', async () => {
    backend.answers = [asksFor('server_list_saved', {}), asksFor('remote_list', { path: '/b' })];
    backend.tool = async () => { backend.account = '2:2'; return { success: true }; };
    await send('list');
    expect(tools().map(call => call.args?.expectedAccount)).toEqual(['1:1', '1:1']);
    expect(sent('prepare_ai_tool_approval').map(call => call.args?.expectedAccount)).toEqual(['1:1', '1:1']);
});

describe('the preview of an edit', () => {
    const edit = (path: string) => ({ id: `edit-${path}`, name: 'remote_edit', arguments: { path, find: 'x', replace: 'y' } });
    const previews = () => tools().filter(call => call.args?.toolName === 'preview_edit');
    const asks = async (paths: string[]) => {
        backend.answers = [asksFor('tool_search', { query: 'remote_edit' }), { content: '', model: 'm', tool_calls: paths.map(edit) }];
        await send('edit');
    };
    it.each([['one edit', ['/a']], ['several', ['/a', '/b']]])('is a call of the turn, which Stop ends (%s)', async (_, paths) => {
        backend.tool = args => (args.toolName === 'preview_edit' ? new Promise(() => {}) : Promise.resolve({ success: true }));
        await asks(paths);
        expect(previews()).toHaveLength(paths.length);
        await render(true);
        const [stopped] = sent('ai_cancel_tool_turn').map(call => call.args?.turnId);
        expect(stopped).toBeTruthy();
        for (const preview of previews()) expect(preview.args).toMatchObject({ turnId: stopped, expectedGuiTarget: 4, expectedAccount: '1:1' });
    });
    it.each([['one edit', ['/a']], ['several', ['/a', '/b']]])('ends the turn when its connection is gone (%s)', async (_, paths) => {
        backend.tool = async args => { if (args.toolName === 'preview_edit') throw 'CONNECTION_CHANGED: the remote target changed; nothing was done'; return { success: true }; };
        await asks(paths);
        expect(previews().length).toBeGreaterThan(0);
        expect(notices()).toBe(1);
        expect(host.textContent).not.toContain('ai.toolApproval');
    });
    it('leaves the approval on screen when it only fails', async () => {
        backend.tool = async args => { if (args.toolName === 'preview_edit') throw 'Permission denied'; return { success: true }; };
        await asks(['/a']);
        expect(notices()).toBe(0);
        expect(host.textContent).toContain('ai.toolApproval');
    });
});

describe('a transfer plan', () => {
    const plan = { operations: [{ id: 'op', toolName: 'remote_list', args: { path: '/planned' }, dependsOn: [] }], direction: 'download', destination: '/d', summary: 'plan', warnings: [] };
    /** Puts what the chat holds on screen, as the real conversation does. */
    const showChat = (messages: unknown[]) => { conversations.messages = messages as typeof conversations.messages; return render(false); };
    const runPlan = async () => {
        const button = [...host.querySelectorAll('button')].find(item => item.textContent === 'ai.executeOperations');
        if (!button) throw new Error(`no button runs the plan: ${host.textContent}`);
        backend.calls = [];
        await act(async () => button.click());
        await settle();
    };
    afterEach(() => { conversations.messages = [{ id: 'first', role: 'user', content: 'first', timestamp: new Date(0) }]; });

    it('runs on the server it was reviewed for, whatever is open by then', async () => {
        backend.answers = [asksFor('tool_search', { query: 'generate_transfer_plan' }), asksFor('generate_transfer_plan', {})];
        backend.tool = async args => (args.toolName === 'generate_transfer_plan' ? plan : { success: true });
        await send('plan');
        await showChat(chat.said);
        Object.assign(backend, { epoch: 9, owner: '2:2', account: '2:2' });
        await runPlan();
        expect(tools().map(call => [call.args?.toolName, call.args?.expectedGuiTarget, call.args?.expectedAccount])).toEqual([['remote_list', 4, '1:1']]);
    });

    it('keeps the server it was made on when another tool of its step moves the turn', async () => {
        let moved = () => {};
        const other = new Promise<void>(resolve => { moved = resolve; });
        backend.answers = [asksFor('tool_search', { query: 'generate_transfer_plan' }), asksFor('tool_search', { query: 'gui_run' }), { content: '', model: 'm', tool_calls: [
            { id: 'plan', name: 'generate_transfer_plan', arguments: {} }, { id: 'gui', name: 'gui_run', arguments: { intent: 'connect', profile_id: 'p' } }] }];
        backend.tool = async args => {
            if (args.toolName === 'gui_run') { setTimeout(moved, 5); return { ok: true, gui_target: 9 }; }
            if (args.toolName !== 'generate_transfer_plan') return { success: true };
            await other;
            return plan;
        };
        // The mode in which neither waits for the user, so they run together.
        await act(async () => { window.dispatchEvent(new CustomEvent('agent-mode-changed', { detail: 'expert' })); });
        await send('plan and connect');
        await settle();
        expect(tools().map(call => call.args?.toolName), 'setup: the two run in one step').toEqual(expect.arrayContaining(['generate_transfer_plan', 'gui_run']));
        await showChat(chat.said);
        await runPlan();
        expect(tools().map(call => [call.args?.toolName, call.args?.expectedGuiTarget])).toEqual([['remote_list', 4]]);
    });

    it('of a chat opened again names no connection, so it reaches none', async () => {
        await showChat([{ id: 'saved', role: 'assistant', content: 'plan', timestamp: new Date(0), toolResultData: { kind: 'transfer_plan', plan } }]);
        await runPlan();
        expect(tools().map(call => [call.args?.toolName, call.args?.expectedGuiTarget, call.args?.expectedAccount])).toEqual([['remote_list', undefined, undefined]]);
    });
});

describe('a branch', () => {
    const plan = { operations: [{ id: 'op', toolName: 'remote_list', args: { path: '/planned' }, dependsOn: [] }], direction: 'download', destination: '/d', summary: 'plan', warnings: [] };
    const buttons = (title: string) => [...host.querySelectorAll<HTMLButtonElement>(`button[title="${title}"]`)];
    /** Clicks it even when it is off, as a click already on its way would. */
    const fork = () => act(async () => {
        const [button] = buttons('ai.branch.fork');
        const { onClick } = Object.entries(button).find(([key]) => key.startsWith('__reactProps'))![1] as { onClick: () => void };
        onClick();
    });
    beforeEach(async () => {
        conversations.forkConversation.mockClear();
        conversations.messages = [{ id: 'said', role: 'assistant', content: 'plan', timestamp: new Date(0), toolResultData: { kind: 'transfer_plan', plan } } as never];
        await render(false);
    });
    afterEach(() => { conversations.messages = [{ id: 'first', role: 'user', content: 'first', timestamp: new Date(0) }]; });

    it.each([
        ['an answer is on its way', async (wait: Promise<unknown>) => { backend.answers = [wait]; await send('go'); }],
        ['a transfer plan runs', async (wait: Promise<unknown>) => {
            backend.tool = () => wait;
            await act(async () => [...host.querySelectorAll('button')].find(item => item.textContent === 'ai.executeOperations')!.click());
            await settle();
        }],
    ])('cannot be made while %s', async (_, start) => {
        expect(buttons('ai.branch.fork')[0].disabled).toBe(false);
        let finish = (_value: unknown) => {};
        await start(new Promise(resolve => { finish = resolve; }));
        expect(buttons('ai.branch.fork')[0].disabled).toBe(true);
        backend.calls = [];
        await fork();
        expect(conversations.forkConversation).not.toHaveBeenCalled();
        // Nor does it stop what runs.
        expect(sent('ai_cancel_tool_turn')).toHaveLength(0);
        finish({ success: true, content: 'done', model: 'm' });
        await settle();
        expect(buttons('ai.branch.fork')[0].disabled).toBe(false);
        await fork();
        expect(conversations.forkConversation).toHaveBeenCalledWith('said');
    });
});

it('does not send the next account what the chat said under the one before', async () => {
    const said = (id: string, content: string) => ({ id, role: 'user', content, timestamp: new Date(0) });
    conversations.messages = [said('h1', 'SAID-UNDER-A')];
    await render(false);
    await send('one');
    expect(JSON.stringify(sent('ai_chat'))).toContain('SAID-UNDER-A');
    backend.calls = [];
    // Changed by another program: the window has heard nothing.
    backend.account = '2:2';
    await send('two');
    expect(sent('ai_chat')).toHaveLength(1);
    expect(JSON.stringify(sent('ai_chat'))).not.toContain('SAID-UNDER-A');
    expect(host.textContent).toContain('SAID-UNDER-A');
    backend.calls = [];
    conversations.messages = [...conversations.messages, said('h2', 'SAID-UNDER-B')];
    await render(false);
    await send('three');
    expect(JSON.stringify(sent('ai_chat'))).toContain('SAID-UNDER-B');
    expect(JSON.stringify(sent('ai_chat'))).not.toContain('SAID-UNDER-A');
    conversations.messages = [said('first', 'first')];
});

describe('a message that never reached the model', () => {
    // As in a window just opened.
    beforeEach(() => { Object.assign(accountHistory, createAccountHistory()); conversations.messages = []; });
    afterEach(() => { conversations.messages = [{ id: 'first', role: 'user', content: 'first', timestamp: new Date(0) }]; });
    /** The next message, with what the chat holds by now on screen. */
    const goOn = async (text: string) => {
        conversations.messages = chat.said as unknown as typeof conversations.messages;
        await render(false, '/work');
        backend.calls = [];
        await send(text);
        return JSON.stringify(sent('ai_chat'));
    };
    const fails = async (text: string) => {
        const { settings } = backend;
        backend.settings = '';
        const seen = await goOn(text);
        expect(seen, 'setup: it reached the model').toBe('[]');
        expect(JSON.stringify(chat.said), 'setup: it is not in the chat').toContain(text);
        backend.settings = settings;
    };

    it('is of the account it was sent under, also when it is the first one', async () => {
        await fails('SAID-UNDER-A');
        backend.account = '2:2';
        const seen = await goOn('two');
        expect(seen).toContain('two');
        expect(seen).not.toContain('SAID-UNDER-A');
    });

    it('is not sent when the account before it is in use again', async () => {
        await goOn('one');
        backend.account = '2:2';
        await fails('SAID-UNDER-B');
        backend.account = '1:1';
        const seen = await goOn('three');
        expect(seen).toContain('three');
        expect(seen).not.toContain('SAID-UNDER-B');
    });

    it('takes nothing from the chat of its account when it is stopped before the settings are read', async () => {
        await goOn('SAID-BEFORE');
        let read = () => {};
        backend.settingsRead = new Promise<void>(resolve => { read = resolve; });
        expect(await goOn('stopped')).toBe('[]');
        const stop = [...host.querySelectorAll('button')].find(button => button.title === 'ai.stopGeneration');
        await act(async () => stop!.click());
        await act(async () => read());
        await settle();
        backend.settingsRead = undefined;
        expect(await goOn('three')).toContain('SAID-BEFORE');
    });

    it('is of its account too when it went to the local workers', async () => {
        backend.delegate = async () => ({ answer: 'READ-UNDER-A', workers: [], inputTokens: 1, outputTokens: 1 });
        await render(false, '/work');
        const toggle = () => act(async () => [...host.querySelectorAll('button')].find(button => button.textContent?.includes('ai.delegateLocal'))!.click());
        await toggle();
        await goOn('ASKED-UNDER-A');
        expect(sent('ai_delegate_local')).toHaveLength(1);
        expect(JSON.stringify(chat.said), 'setup: the answer is not in the chat').toContain('READ-UNDER-A');
        await toggle();
        backend.account = '2:2';
        const seen = await goOn('two');
        expect(seen).toContain('two');
        expect(seen).not.toContain('UNDER-A');
    });
});

it('ends the turn at the lock, and does not resume it', async () => {
    let finish = (_: unknown) => {};
    backend.answers = [asksFor('remote_list', { path: '/a' }), asksFor('remote_list', { path: '/b' })];
    backend.tool = () => new Promise(resolve => { finish = resolve; });
    await send('list');
    expect(tools()).toHaveLength(1);
    await render(true);
    expect(sent('ai_cancel_tool_turn')).toHaveLength(1);
    await render(false);
    await act(async () => finish({ success: true }));
    await settle();
    expect(tools()).toHaveLength(1);
    expect(sent('ai_chat')).toHaveLength(1);
    expect(notices()).toBe(1);
    // The one that ran on is named, and then how it ended.
    expect(chat.said.slice(-2).map(message => message.content)).toEqual(['ai.stoppedTool.finished', STOPPED]);
    expect(status).toBe('idle');
});

it('ends the turn before the lock is painted, not after it', async () => {
    backend.answers = [asksFor('remote_list', { path: '/a' })];
    backend.tool = () => new Promise(() => {});
    let ended = -1;
    // Beside the chat, so its layout phase comes right after the one of the chat.
    const Beside = ({ locked }: { locked: boolean }) => {
        useLayoutEffect(() => { if (locked) ended = sent('ai_cancel_tool_turn').length; }, [locked]);
        return null;
    };
    const both = (locked: boolean) => act(async () => root.render(h(Fragment, null, h(AIChat, { appLocked: locked }), h(Beside, { locked }))));
    await both(false);
    await send('list');
    expect(tools()).toHaveLength(1);
    await both(true);
    expect(ended).toBe(1);
});

it.each([
    ['the lock', () => render(true, '/work')],
    ['a change of account', () => accountChanged(true)],
])('says nothing of what a worker read when it answers after %s', async (_, interrupt) => {
    let finish = (_result: unknown) => {};
    backend.delegate = () => new Promise(resolve => { finish = resolve; });
    await render(false, '/work');
    const toggle = [...host.querySelectorAll('button')].find(button => button.textContent?.includes('ai.delegateLocal'))!;
    await act(async () => toggle.click());
    await send('read the reports');
    expect(sent('ai_delegate_local')).toHaveLength(1);
    await interrupt();
    expect(sent('ai_cancel_delegation')).toHaveLength(1);
    await render(false, '/work');
    await act(async () => finish({ answer: 'SECRET-OF-A', workers: [], inputTokens: 1, outputTokens: 1 }));
    await settle();
    expect(chat.said.map(message => message.content).join()).not.toContain('SECRET-OF-A');
    expect(host.textContent).not.toContain('SECRET-OF-A');
    expect(notices()).toBe(1);
});

it('asks for the approval in the name of the turn that is stopped', async () => {
    backend.answers = [asksFor('remote_list', { path: '/a' })];
    backend.approval = { approvalRequired: true, requestId: 'req', allowSessionGrant: true };
    await send('list');
    const [grant] = sent('grant_ai_tool_approval');
    expect(grant.args?.turnId).toBeTruthy();
    await render(true);
    expect(sent('ai_cancel_tool_turn').map(call => call.args?.turnId)).toEqual([grant.args?.turnId]);
    expect(tools()).toHaveLength(0);
});

it('ends the turn when the approval was asked of the account before', async () => {
    backend.answers = [asksFor('remote_list', { path: '/a' })];
    backend.approval = { approvalRequired: true, requestId: 'req', allowSessionGrant: true };
    backend.grant = () => Promise.reject('CONNECTION_CHANGED: the account changed or was locked; nothing was done');
    await send('list');
    expect(sent('ai_chat')).toHaveLength(1);
    expect(tools()).toHaveLength(0);
    expect(notices()).toBe(1);
});

it('drops an approval still on screen at the lock', async () => {
    backend.answers = [asksFor('tool_search', { query: 'remote_edit' }), asksFor('remote_edit', { path: '/a', find: 'x', replace: 'y' })];
    backend.tool = async () => ({ success: true, original: 'x', modified: 'y' });
    await send('edit');
    expect(host.textContent).toContain('ai.toolApproval');
    await render(true);
    expect(host.textContent).not.toContain('ai.toolApproval');
    await render(false);
    expect(host.textContent).not.toContain('ai.toolApproval');
});

it('drops an approval still on screen when the account changes', async () => {
    backend.answers = [asksFor('tool_search', { query: 'remote_edit' }), asksFor('remote_edit', { path: '/a', find: 'x', replace: 'y' })];
    backend.tool = async () => ({ success: true, original: 'x', modified: 'y' });
    await send('edit');
    const preview = tools().find(call => call.args?.toolName === 'preview_edit');
    expect(preview?.args?.expectedGuiTarget).toBe(4);
    expect(host.textContent).toContain('ai.toolApproval');
    await accountChanged(false);
    expect(host.textContent).toContain('ai.toolApproval');
    await accountChanged(true);
    expect(host.textContent).not.toContain('ai.toolApproval');
    expect(notices()).toBe(1);
});

describe('an approval still on screen when another turn starts', () => {
    const plan = { operations: [{ id: 'op', toolName: 'remote_list', args: { path: '/planned' }, dependsOn: [] }], direction: 'download', destination: '/d', summary: 'plan', warnings: [] };
    const click = async (label: string) => {
        const button = [...host.querySelectorAll('button')].find(item => item.textContent?.includes(label));
        if (!button) throw new Error(`no button ${label}: ${host.textContent}`);
        await act(async () => button.click());
        await settle();
    };
    beforeEach(async () => {
        conversations.messages = [{ id: 'planned', role: 'assistant', content: 'plan', timestamp: new Date(0), toolResultData: { kind: 'transfer_plan', plan } }] as unknown as typeof conversations.messages;
        await render(false, '/work');
        backend.answers = [asksFor('tool_search', { query: 'remote_edit' }), asksFor('remote_edit', { path: '/a', find: 'x', replace: 'y' })];
        backend.tool = async () => ({ success: true, original: 'x', modified: 'y' });
        await send('edit');
        expect(host.textContent, 'setup: no approval on screen').toContain('ai.toolApproval');
    });
    afterEach(() => { conversations.messages = [{ id: 'first', role: 'user', content: 'first', timestamp: new Date(0) }]; });
    const leftAsCancelled = () => {
        expect(host.textContent, 'the approval outlived its turn').not.toContain('ai.toolApproval');
        expect(sent('ai_cancel_tool_turn'), 'the turn is still open in the backend').toHaveLength(1);
        expect(notices(), 'no connection changed').toBe(0);
        expect(chat.said.filter(message => message.content === 'ai.mcpClient.errors.toolCancelled')).toHaveLength(1);
    };

    it('goes with its turn when the message is for the local workers', async () => {
        backend.delegate = async () => ({ answer: 'done', workers: [], inputTokens: 1, outputTokens: 1 });
        await click('ai.delegateLocal');
        await send('delegate');
        expect(sent('ai_delegate_local')).toHaveLength(1);
        leftAsCancelled();
    });

    it('goes with its turn when a transfer plan runs', async () => {
        await click('ai.executeOperations');
        expect(tools().filter(call => call.args?.toolName === 'remote_list')).toHaveLength(1);
        leftAsCancelled();
    });
});

it('ends the turn when the backend says the connection changed, without a retry', async () => {
    backend.answers = [asksFor('remote_list', { path: '/a' })];
    backend.tool = async () => { throw new Error('CONNECTION_CHANGED: the connection timeout'); };
    await send('list');
    expect(tools()).toHaveLength(1);
    expect(sent('ai_chat')).toHaveLength(1);
    expect(notices()).toBe(1);
});

it('reads the marker in the name of a file as an ordinary failure', async () => {
    backend.answers = [asksFor('remote_list', { path: '/a' })];
    backend.tool = async () => { throw new Error('Permission denied on /srv/CONNECTION_CHANGED: notes'); };
    await send('list');
    expect(sent('ai_chat')).toHaveLength(2);
    expect(notices()).toBe(0);
});

it('says nothing when no turn was running', async () => {
    await send('hello');
    await render(true);
    await accountChanged(true);
    expect(notices()).toBe(0);
});

// The window keeps the connection, the selection and the remote file of the
// account before: each of these goes out with a message, no tool asked.
const OF_A = { isConnected: true, connectionOwner: '1:1', providerType: 'webdav', serverHost: 'HOST-OF-A', serverPort: 8443, serverUser: 'USER-OF-A',
    remotePath: '/FOLDER-OF-A', selectedFiles: ['SELECTED-OF-A'], activeFilePanel: 'remote' as const,
    editorFileName: 'EDITOR-OF-A', editorFilePath: '/EDITOR-OF-A', editorFileIsRemote: true, editorFileOwner: '1:1' };
const shows = (props: Record<string, unknown>) => act(async () => root.render(h(AIChat, { appLocked: false, ...props })));
// The ids of a turn and of a request are random: four of their digits can be the port.
const UUID = /[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}/g;
const told = async () => { await send('fix the build and refactor the code'); return JSON.stringify(sent('ai_chat')).replace(UUID, ''); };
const SECRETS = ['HOST-OF-A', '8443', 'USER-OF-A', 'FOLDER-OF-A', 'SELECTED-OF-A', 'EDITOR-OF-A'];

it('tells the model of the connection of the account that writes', async () => {
    await shows(OF_A);
    const text = await told();
    for (const secret of SECRETS) expect(text).toContain(secret);
});

it.each([
    ['another account opened the connection', { holds: false }],
    ['whose it is cannot be read', { ownerRead: false }],
    ['the connection is new and the page still shows the one before', { owner: '2:2' }],
])('tells the model nothing of it when %s', async (_, change) => {
    Object.assign(backend, change);
    await shows(OF_A);
    const text = await told();
    expect(sent('ai_chat')).toHaveLength(1);
    for (const secret of SECRETS) expect(text).not.toContain(secret);
    expect(text).toContain('a connection is open that belongs to another account');
});

it('does not name the file another account left in the editor, on a connection of its own', async () => {
    backend.owner = '2:2';
    await shows({ ...OF_A, connectionOwner: '2:2', serverHost: 'HOST-OF-B' });
    const text = await told();
    expect(text).toContain('HOST-OF-B');
    expect(text).not.toContain('EDITOR-OF-A');
});

it('names a local file in the editor whatever the connection', async () => {
    backend.holds = false;
    await shows({ ...OF_A, editorFileName: 'notes.txt', editorFilePath: '/home/u/notes.txt', editorFileIsRemote: false, editorFileOwner: undefined });
    expect(await told()).toContain('notes.txt');
});

it('lists the MCP tools again when the account changes, and only then', async () => {
    mcp.reset.mockClear();
    await accountChanged(false);
    expect(mcp.reset).not.toHaveBeenCalled();
    await accountChanged(true);
    expect(mcp.reset).toHaveBeenCalledTimes(1);
});
