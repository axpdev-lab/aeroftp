// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { AIChat } from './AIChat';
import { getDefaultAISettings } from '../../types/ai';

type Call = { command: string; args?: Record<string, unknown> };
const backend = vi.hoisted(() => ({
    calls: [] as Call[], epoch: 4, owner: '1:1', holds: true, ownerRead: true, answers: [] as unknown[], settings: '', approval: { approvalRequired: false } as Record<string, unknown>,
    grant: (): Promise<unknown> => new Promise(() => {}),
    tool: (async () => ({ success: true })) as (args: Record<string, unknown>) => Promise<unknown>,
    delegate: (async () => undefined) as () => Promise<unknown>,
}));
const mcp = vi.hoisted(() => ({ reset: vi.fn() }));
const chat = vi.hoisted(() => ({ said: [] as Array<{ role: string; content: string }> }));
const conversations = vi.hoisted(() => ({
    // One message, so the list with the approvals is on screen instead of the welcome page.
    messages: [{ id: 'first', role: 'user', content: 'first', timestamp: new Date(0) }], conversations: [], activeConversationId: null,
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
    if (command === 'get_credential') return args?.account === 'config_ai_settings' ? backend.settings : 'FIXTURE-KEY';
    if (command === 'list_plugins') return [];
    if (command === 'provider_gui_owner') {
        if (!backend.ownerRead) throw new Error('STORE_NOT_READY');
        return { target: backend.epoch, owner: backend.owner, holds: backend.holds };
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
    settings.providers = [{ id: 'p', name: 'Fixture Provider', type: 'custom', baseUrl: 'http://127.0.0.1:1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    settings.models = [{ id: 'm', providerId: 'p', name: 'fixture-model', displayName: 'Fixture', isEnabled: true, isDefault: true,
        maxTokens: 4096, supportsStreaming: false, supportsTools: true, supportsVision: false }];
    Object.assign(backend, { calls: [], epoch: 4, owner: '1:1', holds: true, ownerRead: true, answers: [], approval: { approvalRequired: false }, grant: () => new Promise(() => {}), settings: JSON.stringify(settings), tool: async () => ({ success: true }) });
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
    expect(status).toBe('idle');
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
const OF_A = { isConnected: true, providerType: 'webdav', serverHost: 'HOST-OF-A', serverPort: 8443, serverUser: 'USER-OF-A',
    remotePath: '/FOLDER-OF-A', selectedFiles: ['SELECTED-OF-A'], activeFilePanel: 'remote' as const,
    editorFileName: 'EDITOR-OF-A', editorFilePath: '/EDITOR-OF-A', editorFileIsRemote: true, editorFileOwner: '1:1' };
const shows = (props: Record<string, unknown>) => act(async () => root.render(h(AIChat, { appLocked: false, ...props })));
const told = async () => { await send('fix the build and refactor the code'); return JSON.stringify(sent('ai_chat')); };
const SECRETS = ['HOST-OF-A', '8443', 'USER-OF-A', 'FOLDER-OF-A', 'SELECTED-OF-A', 'EDITOR-OF-A'];

it('tells the model of the connection of the account that writes', async () => {
    await shows(OF_A);
    const text = await told();
    for (const secret of SECRETS) expect(text).toContain(secret);
});

it.each([
    ['another account opened the connection', { holds: false }],
    ['whose it is cannot be read', { ownerRead: false }],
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
    await shows({ ...OF_A, serverHost: 'HOST-OF-B' });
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
