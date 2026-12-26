// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { cleanupHistory, clearAllHistory } from '../../utils/chatHistory';
import type { Message } from './aiChatTypes';
import { accountHistory, createAccountHistory, reviewedPlans } from './aiChatTurnTarget';
import { useAIChatConversations } from './useAIChatConversations';
import { keepLateOutcome, withKeptOutcomes } from './aiChatStoppedTools';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

/** `ai_chat.db` as the backend serves it: a message of a missing conversation is refused. */
interface Row { id: string; content: string; tool_calls?: string | null }
interface Database { sessions: Map<string, { title: string; messages: Row[]; branches: Map<string, Row[]>; active?: string | null }> }
const empty = (): Database => ({ sessions: new Map() });
let db: Database;
let users: { id: number; createdAt: number; isActive: boolean }[];
let failing: string | null;
/** Whether the list of the conversations stops before this one, as it does after 200. */
let beyondTheList: boolean;

const upsert = (rows: Row[], { id, content, tool_calls }: Row) => {
    const row = rows.find((one) => one.id === id);
    const kept = { content, ...(tool_calls ? { tool_calls } : {}) };
    if (row) Object.assign(row, kept); else rows.push({ id, ...kept });
};
/** The rows of every branch share one table: an id already there is updated where it is. */
const upsertInBranch = (branch: Row[], row: Row) => {
    const rows = [...db.sessions.values()].flatMap((one) => [...one.branches.values()]);
    upsert(rows.find((one) => one.some(({ id }) => id === row.id)) ?? branch, row);
};
const backend = async (command: string, args: Record<string, unknown> = {}): Promise<unknown> => {
    if (command === failing) throw new Error('database is locked');
    const { id, sessionId, branchId, title, message, messages } = args as { id: string; sessionId: string; branchId: string; title: string; message: Row; messages: Row[] };
    const session = db.sessions.get(sessionId);
    switch (command) {
        case 'user_partitions_list_users': return users;
        case 'chat_history_create_session':
            if (db.sessions.has(id)) throw new Error('UNIQUE constraint failed');
            db.sessions.set(id, { title, messages: [], branches: new Map() });
            return {};
        case 'chat_history_save_message':
            if (!session) throw new Error('Insert message: FOREIGN KEY constraint failed');
            return upsert(session.messages, message);
        case 'chat_history_create_branch':
            if (!session || session.branches.has(branchId)) throw new Error('constraint failed');
            session.branches.set(branchId, []);
            session.active = branchId;
            return messages.forEach((row) => upsertInBranch(session.branches.get(branchId)!, row));
        case 'chat_history_save_branch_message': {
            const branch = [...db.sessions.values()].map((one) => one.branches.get(branchId)).find(Boolean);
            if (!branch) throw new Error('Save branch message: FOREIGN KEY constraint failed');
            return upsertInBranch(branch, message);
        }
        // It reads the branch by its id alone, whose ever it is.
        case 'chat_history_switch_branch':
            if (session) session.active = branchId;
            return [...db.sessions.values()].map((one) => one.branches.get(branchId)).find(Boolean) ?? [];
        case 'chat_history_list_sessions':
            return beyondTheList ? [] : [...db.sessions].map(([one, { title: name }]) => ({ id: one, title: name, total_tokens: 0, created_at: 1, updated_at: 1 }));
        case 'chat_history_get_session':
            if (!session) throw new Error('Session not found');
            return {
                session: { id: sessionId, title: session.title, total_tokens: 0, message_count: session.messages.length, created_at: 1, updated_at: 1 }, active_branch_id: session.active ?? null,
                messages: session.messages.slice(0, 2000).map((row) => ({ ...row, session_id: sessionId, role: 'user', tokens_in: 0, tokens_out: 0, model: null, created_at: 1 })),
                branches: [...session.branches.keys()].map((branch) => ({ id: branch, name: branch, parent_message_id: 'm1', created_at: 1 })),
            };
        case 'chat_history_update_session_title': if (session) session.title = title; return;
        case 'chat_history_delete_branch': return void session?.branches.delete(branchId);
        case 'chat_history_delete_session': return void db.sessions.delete(sessionId);
        case 'chat_history_clear_all': return db.sessions.clear();
        case 'chat_history_cleanup': { const count = db.sessions.size; db.sessions.clear(); return count; }
        default: return null;
    }
};

/** Holds the first answer to `command` on `sessionId` until the returned function is called. */
const hold = (command: string, sessionId: string) => {
    let go = () => {};
    let wait: Promise<void> | null = new Promise<void>((resolve) => { go = resolve; });
    vi.mocked(invoke).mockImplementation((async (called: string, args: Record<string, unknown>) => {
        const held = called === command && args.sessionId === sessionId ? wait : null;
        if (held) wait = null;
        try { return await backend(called, args); } finally { await held; }
    }) as typeof invoke);
    return go;
};
const said = (...ids: number[]): Message[] => ids.map((id) => ({ id: `m${id}`, role: 'user', content: `text ${id}`, timestamp: new Date(id) }));
const ids = (rows?: Row[]) => rows?.map((row) => row.id);

describe('the open conversation and the history on disk', () => {
    let chat: ReturnType<typeof useAIChatConversations>;
    let root: Root;
    const complete = (messages: Message[]) => withKeptOutcomes(messages, (key) => key);
    const Probe = () => { chat = useAIChatConversations(complete); return null; };
    const persist = (messages: Message[]) => act(async () => { chat.setMessages(messages); await chat.persistConversation(messages); });
    const stored = () => ids(db.sessions.get(chat.activeConversationId!)?.messages);

    beforeEach(async () => {
        Object.assign(accountHistory, createAccountHistory());
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        vi.mocked(invoke).mockImplementation(backend as typeof invoke);
        vi.spyOn(console, 'error').mockImplementation(() => {});
        db = empty();
        users = [{ id: 1, createdAt: 100, isActive: true }];
        failing = null;
        beyondTheList = false;
        root = createRoot(document.createElement('div'));
        await act(async () => root.render(createElement(Probe)));
        await persist(said(1, 2));
        expect(stored()).toEqual(['m1', 'm2']);
    });
    afterEach(async () => { await act(async () => root.unmount()); vi.restoreAllMocks(); });

    it('saves again a message whose save failed, and says so until then', async () => {
        failing = 'chat_history_save_message';
        await persist(said(1, 2, 3));
        expect(stored()).toEqual(['m1', 'm2']);
        expect(chat.historyUnsaved).toBe(true);
        failing = null;
        await persist(said(1, 2, 3, 4));
        expect(stored()).toEqual(['m1', 'm2', 'm3', 'm4']);
        expect(chat.historyUnsaved).toBe(false);
    });

    // The tool of a stopped turn ends while the chat that names it is not on screen, or is being read.
    it.each([['closed', 'run-1'], ['reopened', 'run-2'], ['forked', 'run-3']])('says how a stopped tool ended while the chat was %s, and saves it', async (how, run) => {
        const id = chat.activeConversationId!;
        const conversation = { id, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 };
        const [note] = said(3);
        await persist([...said(1, 2), { ...note, content: 'ai.stoppedTool.unknown', stoppedTools: [{ id: run, name: 'remote_edit', outcome: 'unknown' }] }]);
        const ended = () => {
            keepLateOutcome(run, 'finished');
            chat.setMessages((messages) => complete(messages));
        };
        if (how === 'closed') {
            await act(async () => chat.startNewChat());
            await act(async () => ended());
            await act(async () => chat.switchConversation(conversation));
        } else {
            const go = hold(how === 'forked' ? 'chat_history_create_branch' : 'chat_history_get_session', id);
            let shown = Promise.resolve();
            await act(async () => { shown = how === 'forked' ? chat.forkConversation('m3') : chat.switchConversation(conversation); });
            // In one step: what was read is shown before React has drawn the end.
            await act(async () => { ended(); go(); await shown; });
        }
        expect(chat.activeBranchId !== null, 'setup: the fork is open').toBe(how === 'forked');
        expect(chat.messages.map((message) => message.content)).toEqual(['text 1', 'text 2', 'ai.stoppedTool.finished']);
        expect(chat.messages[2].stoppedTools?.[0].outcome).toBe('finished');
        await act(async () => chat.persistConversation(chat.messages));
        const session = db.sessions.get(id)!;
        const rows = how === 'forked' ? session.branches.get(chat.activeBranchId!)! : session.messages;
        expect(rows[2].content).toBe('ai.stoppedTool.finished');
    });

    it('keeps what its messages say of tools, in a branch and out of it', async () => {
        const tools: Partial<Message>[] = [{ toolName: 'local_read' }, { refusedTools: ['remote_edit'] }, { stoppedTools: [{ id: 'run', name: 'shell_execute', outcome: 'unknown' }] }];
        const messages = said(1, 2, 3).map((message, index) => ({ ...message, ...tools[index] }));
        const kept = () => chat.messages.map(({ toolName, refusedTools, stoppedTools }) => JSON.parse(JSON.stringify({ toolName, refusedTools, stoppedTools })));
        const reopen = async () => {
            const { id, title } = { id: chat.activeConversationId!, title: '' };
            await act(async () => chat.startNewChat());
            expect(chat.messages, 'setup: another chat is open').toEqual([]);
            await act(async () => chat.switchConversation({ id, title, messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }));
        };
        await act(async () => chat.startNewChat());
        await persist(messages);
        await reopen();
        expect(kept()).toEqual(tools);
        await act(async () => chat.forkConversation('m3'));
        expect(chat.activeBranchId, 'setup: on the branch').not.toBeNull();
        await persist([...chat.messages, { ...said(4)[0], toolName: 'local_list' }]);
        await reopen();
        expect(chat.activeBranchId).not.toBeNull();
        expect(kept()).toEqual([...tools, { toolName: 'local_list' }]);
    });

    it('goes back whole into a history that an import replaced', async () => {
        db = empty();
        await persist(said(1, 2, 3));
        expect(stored()).toEqual(['m1', 'm2', 'm3']);
        expect(db.sessions.get(chat.activeConversationId!)?.title).toBe('text 1');
        expect(chat.historyUnsaved).toBe(false);
    });

    it('fills what a shorter copy in the backup lacks', async () => {
        db.sessions.get(chat.activeConversationId!)!.messages = [{ id: 'm1', content: 'text 1' }];
        await persist(said(1, 2, 3));
        expect(stored()?.sort()).toEqual(['m1', 'm2', 'm3']);
    });

    it('puts back the end of an answer the backup has cut short', async () => {
        db.sessions.get(chat.activeConversationId!)!.messages[1].content = 'te';
        await persist(said(1, 2, 3));
        expect(db.sessions.get(chat.activeConversationId!)?.messages.map(({ content }) => content)).toEqual(['text 1', 'text 2', 'text 3']);
        expect(chat.historyUnsaved).toBe(false);
    });

    it('puts back what is missing past the messages one answer holds', async () => {
        const many = Array.from({ length: 2004 }, (_, at) => at + 1);
        await persist(said(...many));
        db.sessions.get(chat.activeConversationId!)!.messages.length = 2001;
        await persist(said(...many, 2005));
        expect(stored()).toHaveLength(2005);
        expect(chat.historyUnsaved).toBe(false);
    });

    it('puts nothing in the copy another account restored', async () => {
        db.sessions.get(chat.activeConversationId!)!.messages.pop();
        users = [{ id: 1, createdAt: 200, isActive: true }];
        await persist(said(1, 2, 3));
        expect(stored()).toEqual(['m1']);
        expect(chat.historyUnsaved).toBe(true);
    });

    it('is still saved when only the account in use changed', async () => {
        users = [{ id: 1, createdAt: 100, isActive: false }, { id: 2, createdAt: 100, isActive: true }];
        await persist(said(1, 2, 3));
        expect(stored()).toEqual(['m1', 'm2', 'm3']);
        expect(chat.historyUnsaved).toBe(false);
    });

    it('comes back once more when a backup had restored what the user deleted', async () => {
        const id = chat.activeConversationId!;
        const backup = db.sessions.get(id)!;
        await act(async () => chat.handleDeleteConversation(id));
        db.sessions.set(id, backup);
        await act(async () => chat.switchConversation({ id, title: 'text 1', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }));
        db = empty();
        await persist([...chat.messages, ...said(3)]);
        expect(stored()).toEqual(['m1', 'm2', 'm3']);
    });

    it.each([
        ['a new chat', async () => chat.startNewChat()],
        ['the panel closed', async () => {
            root.unmount();
            root = createRoot(document.createElement('div'));
            root.render(createElement(Probe));
        }],
    ])('withholds from the next account what was said last before %s', async (_, leave) => {
        const id = chat.activeConversationId!;
        await accountHistory.of([], Promise.resolve('A'));
        await persist(said(1, 2, 3));
        await act(leave);
        await accountHistory.of([], Promise.resolve('B'));
        await act(async () => chat.switchConversation({ id, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }));
        expect(stored()).toEqual(['m1', 'm2', 'm3']);
        expect(await accountHistory.of(chat.messages, Promise.resolve('B'))).toEqual([]);
    });

    describe('left before what was said last is saved', () => {
        const on = (id: string) => ids(db.sessions.get(id)?.messages);
        const open = (id: string) => act(async () => chat.switchConversation({ id, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }));
        const say = (messages: Message[]) => act(async () => chat.setMessages(messages));
        const newChat = () => act(async () => chat.startNewChat());

        it('for another one, has it, with an answer as far as it came', async () => {
            const first = chat.activeConversationId!;
            await newChat();
            await persist(said(7, 8));
            const second = chat.activeConversationId!;
            await say([...said(7), { ...said(8)[0], content: 'text 8, longer' }, ...said(9)]);
            await open(first);
            expect(db.sessions.get(second)?.messages.map(({ content }) => content)).toEqual(['text 7', 'text 8, longer', 'text 9']);
            expect(on(first)).toEqual(['m1', 'm2']);
            expect(ids(chat.messages as Row[])).toEqual(['m1', 'm2']);
        });

        it('for itself, still shows it', async () => {
            await say(said(1, 2, 3));
            await open(chat.activeConversationId!);
            expect(ids(chat.messages as Row[])).toEqual(['m1', 'm2', 'm3']);
        });

        it('for a new one, has it, and keeps its title', async () => {
            const id = chat.activeConversationId!;
            db.sessions.get(id)!.title = 'renamed';
            await act(async () => chat.loadChatHistory(true));
            await newChat();
            await open(id);
            await say(said(1, 2, 3));
            await newChat();
            expect(on(id)).toEqual(['m1', 'm2', 'm3']);
            expect(db.sessions.get(id)?.title).toBe('renamed');
            expect(chat.messages).toEqual([]);
            expect(chat.activeConversationId).toBeNull();
            await persist(said(4));
            expect(stored()).toEqual(['m4']);
        });

        it.each([['a new one', newChat, null], ['another one', () => open(first()), 'first']])('for %s, is in the history though it never was', async (_, leave, shown) => {
            const id = first();
            await newChat();
            await say(said(9));
            await leave();
            expect([...db.sessions.values()].map(({ messages }) => ids(messages))).toEqual([['m1', 'm2'], ['m9']]);
            expect(chat.activeConversationId).toBe(shown && id);
            expect(chat.conversations).toHaveLength(2);
        });
        const first = () => [...db.sessions.keys()][0];

        it('for a branch of it, has it, and so has the branch left for the main line', async () => {
            const id = chat.activeConversationId!;
            await say(said(1, 2, 3));
            await act(async () => chat.forkConversation('m1'));
            const own = chat.activeBranchId!;
            expect(on(id)).toEqual(['m1', 'm2', 'm3']);
            expect(chat.messages.map(({ content }) => content)).toEqual(['text 1']);
            await say([...chat.messages, ...said(5)]);
            await act(async () => chat.switchBranch(null));
            expect(db.sessions.get(id)?.branches.get(own)?.map(({ content }) => content)).toEqual(['text 1', 'text 5']);
            await say(said(1, 2, 3, 4));
            await act(async () => chat.switchBranch(own));
            expect(on(id)).toEqual(['m1', 'm2', 'm3', 'm4']);
            expect(chat.messages.map(({ content }) => content)).toEqual(['text 1', 'text 5']);
        });

        it('has what was said while the other was read, too', async () => {
            const first = chat.activeConversationId!;
            await newChat();
            await persist(said(7));
            const second = chat.activeConversationId!;
            const go = hold('chat_history_get_session', first);
            let opening = Promise.resolve();
            await act(async () => { opening = chat.switchConversation({ id: first, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }); });
            await say(said(7, 8));
            await act(async () => { go(); await opening; });
            expect(on(second)).toEqual(['m7', 'm8']);
            expect(chat.activeConversationId).toBe(first);
        });

        it('is not read again for one no longer asked for', async () => {
            const first = chat.activeConversationId!;
            await newChat();
            vi.mocked(invoke).mockClear();
            const go = hold('chat_history_get_session', first);
            let opening = Promise.resolve();
            await act(async () => { opening = chat.switchConversation({ id: first, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }); });
            await newChat();
            await say(said(7));
            await act(async () => { go(); await opening; });
            expect(vi.mocked(invoke).mock.calls.filter(([command, args]) => command === 'chat_history_get_session' && (args as { sessionId: string }).sessionId === first)).toHaveLength(1);
            expect(ids(chat.messages as Row[])).toEqual(['m7']);
        });

        it.each([['a new one', newChat], ['itself', () => open(first())]])('does not come back once deleted, nor when left for %s', async (_, leave) => {
            const id = chat.activeConversationId!;
            await newChat();
            await persist(said(7));
            await open(id);
            await say(said(1, 2, 3));
            await act(async () => chat.handleDeleteConversation(id));
            await leave();
            expect([...db.sessions.values()].map(({ messages }) => ids(messages))).toEqual([['m7']]);
            expect(chat.conversations.map((one) => one.id)).not.toContain(id);
        });
    });

    describe('while another one is being opened', () => {
        const texts = () => chat.messages.map(({ content }) => content);
        let first: string;
        let second: string;
        beforeEach(async () => {
            first = chat.activeConversationId!;
            await act(async () => chat.startNewChat());
            await persist(said(7));
            second = chat.activeConversationId!;
        });
        const open = (id: string) => chat.switchConversation({ id, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 });

        it('is saved where it is', async () => {
            const go = hold('chat_history_get_session', first);
            let opening = Promise.resolve();
            await act(async () => { opening = open(first); });
            await persist(said(7, 8));
            expect(ids(db.sessions.get(second)?.messages)).toEqual(['m7', 'm8']);
            expect(ids(db.sessions.get(first)?.messages)).toEqual(['m1', 'm2']);
            await act(async () => { go(); await opening; });
            expect(texts()).toEqual(['text 1', 'text 2']);
        });

        it('leaves the screen to what was asked for last', async () => {
            const go = hold('chat_history_get_session', first);
            await act(async () => {
                const opening = open(first);
                chat.startNewChat();
                go();
                await opening;
            });
            expect(texts()).toEqual([]);
            expect(chat.activeConversationId).toBeNull();
        });

        it('is not put back once another account opened the other', async () => {
            db.sessions.get(second)!.messages = [];
            users = [{ id: 1, createdAt: 200, isActive: true }];
            // Before the screen is drawn again: what is saved is still the one before.
            await act(async () => { await open(first); await chat.persistConversation(said(7, 8)); });
            expect(ids(db.sessions.get(second)?.messages)).toEqual([]);
            expect(ids(db.sessions.get(first)?.messages)).toEqual(['m1', 'm2']);
        });

        it('starts on the main line when the branch it was left on is of another one, or cannot be read', async () => {
            await act(async () => chat.forkConversation('m7'));
            db.sessions.get(first)!.active = chat.activeBranchId;
            await act(async () => open(first));
            expect(texts()).toEqual(['text 1', 'text 2']);
            expect(chat.activeBranchId).toBeNull();
            failing = 'chat_history_switch_branch';
            await act(async () => open(second));
            expect(chat.activeBranchId).toBeNull();
            await persist([...chat.messages, ...said(8)]);
            expect(ids(db.sessions.get(second)?.messages)).toEqual(['m7', 'm8']);
        });
    });

    it.each([
        ['the history refused it', () => { failing = 'chat_history_create_branch'; }],
        ['an import removed the conversation', () => { db = empty(); }],
    ])('stays whole and says so when a branch of it could not be saved (%s)', async (_, change) => {
        change();
        await act(async () => chat.forkConversation('m1'));
        expect(ids(chat.messages as Row[])).toEqual(['m1', 'm2']);
        expect(chat.activeBranchId).toBeNull();
        expect(chat.historyUnsaved).toBe(true);
        failing = null;
        await persist(said(1, 2, 3));
        expect(stored()).toEqual(['m1', 'm2', 'm3']);
        expect(chat.historyUnsaved).toBe(false);
    });

    it.each([
        ['another person has the same number', () => { users = [{ id: 1, createdAt: 200, isActive: true }]; }],
        ['no account is active', () => { users = [{ id: 1, createdAt: 100, isActive: false }]; }],
        ['the accounts cannot be read', () => { failing = 'user_partitions_list_users'; }],
    ])('does not go under an account that did not open it (%s)', async (_, change) => {
        db = empty();
        change();
        await persist(said(1, 2, 3));
        expect(db.sessions.size).toBe(0);
        expect(chat.historyUnsaved).toBe(true);
    });

    it('does not come back once the user deleted it', async () => {
        const { persistConversation } = chat;
        const id = chat.activeConversationId!;
        await act(async () => { await Promise.all([chat.handleDeleteConversation(id), persistConversation(said(1, 2, 3))]); });
        expect(db.sessions.size).toBe(0);
        expect(chat.historyUnsaved).toBe(false);
    });

    it.each([['cleared', () => clearAllHistory()], ['cleaned up', () => cleanupHistory(30)]])('does not come back once the history was %s', async (_, remove) => {
        await act(async () => { await remove(); });
        await persist(said(1, 2, 3));
        expect(db.sessions.size).toBe(0);
        expect(chat.historyUnsaved).toBe(true);
        // The next chat is saved as any other.
        await act(async () => chat.startNewChat());
        expect(chat.historyUnsaved).toBe(false);
        await persist(said(7));
        expect(stored()).toEqual(['m7']);
    });

    describe('on a branch', () => {
        const texts = (rows?: { content: string }[]) => rows?.map((row) => row.content);
        const branch = () => texts([...db.sessions.get(chat.activeConversationId!)!.branches.values()][0]);
        const next = (id: number) => persist([...chat.messages, ...said(id)]);
        const forkAt = async (index: number) => { await act(async () => chat.forkConversation(chat.messages[index].id)); return chat.activeBranchId!; };
        beforeEach(async () => { await act(async () => chat.forkConversation('m2')); });

        it.each([
            ['the import replaced the history', () => { db = empty(); }],
            ['the backup has the conversation without the branch', () => { db.sessions.forEach((session) => session.branches.clear()); }],
            ['the backup has a shorter branch', () => { db.sessions.forEach((session) => session.branches.forEach((rows) => rows.pop())); }],
        ])('goes back whole when %s', async (_, replace) => {
            replace();
            await next(5);
            expect(branch()?.sort()).toEqual(['text 1', 'text 2', 'text 5']);
            expect(chat.historyUnsaved).toBe(false);
        });

        it('puts back the end of an answer the backup has cut short', async () => {
            db.sessions.forEach((session) => session.branches.forEach((rows) => { rows[1].content = 'te'; }));
            await next(5);
            expect(branch()).toEqual(['text 1', 'text 2', 'text 5']);
        });

        it.each([
            ['without the branch', () => { db.sessions.forEach((session) => session.branches.clear()); }],
            ['with a shorter branch', () => { db.sessions.forEach((session) => session.branches.forEach((rows) => rows.pop())); }],
        ])('puts nothing in the copy another account restored %s', async (_, replace) => {
            replace();
            const before = branch();
            users = [{ id: 1, createdAt: 200, isActive: true }];
            await next(5);
            expect(branch()).toEqual(before);
            expect(chat.historyUnsaved).toBe(true);
        });

        it('is saved there when the panel closes', async () => {
            await act(async () => root.unmount());
            root = createRoot(document.createElement('div'));
            await act(async () => root.render(createElement(Probe)));
            // The panel saves as it closes with what its first render gave it.
            const { persistConversation } = chat;
            await persist(said(11, 12));
            await act(async () => chat.forkConversation('m12'));
            await act(async () => persistConversation([...chat.messages, ...said(13)]));
            expect(stored()).toEqual(['m11', 'm12']);
            expect(branch()).toEqual(['text 11', 'text 12', 'text 13']);
        });

        it.each([
            ['the main line', () => chat.switchBranch(null)],
            ['the main line, as it is deleted', () => chat.deleteBranch(chat.activeBranchId!)],
        ])('stays out of the main line while %s is read', async (_, leave) => {
            const go = hold('chat_history_get_session', chat.activeConversationId!);
            let leaving = Promise.resolve();
            await act(async () => { leaving = leave(); });
            let saving = Promise.resolve();
            await act(async () => { saving = chat.persistConversation([...chat.messages, ...said(5)]); });
            await act(async () => { go(); await Promise.all([leaving, saving]); });
            expect(stored()).toEqual(['m1', 'm2']);
            expect(texts(chat.messages)).toEqual(['text 1', 'text 2']);
        });

        it.each([['chat_history_get_session'], ['chat_history_switch_branch']])('does not become the branch of a conversation opened while it is read (%s)', async (slow) => {
            const [own, id] = [chat.activeBranchId!, chat.activeConversationId!];
            await act(async () => chat.switchBranch(null));
            await act(async () => chat.startNewChat());
            await persist(said(7));
            const other = chat.activeConversationId!;
            await act(async () => chat.switchConversation(chat.conversations.find((one) => one.id === id)!));
            const go = hold(slow, id);
            let reading = Promise.resolve();
            await act(async () => { reading = chat.switchBranch(own); });
            await act(async () => chat.switchConversation(chat.conversations.find((one) => one.id === other)!));
            await act(async () => { go(); await reading; });
            expect(db.sessions.get(other)?.active ?? null).toBeNull();
            // Left before it was asked for, it is not the one opened next time.
            if (slow === 'chat_history_get_session') expect(db.sessions.get(id)?.active).toBeNull();
            expect(texts(chat.messages)).toEqual(['text 7']);
            expect(chat.activeBranchId).toBeNull();
        });

        it.each([
            ['made', 'chat_history_create_branch', () => chat.forkConversation(chat.messages[0].id), null],
            ['refused', 'chat_history_create_branch', () => chat.forkConversation(chat.messages[0].id), 'chat_history_create_branch'],
            ['deleted', 'chat_history_get_session', () => chat.deleteBranch(chat.activeBranchId!), null],
        ])('leaves alone the new chat started while it is being %s', async (_, slow, change, refused) => {
            const go = hold(slow, chat.activeConversationId!);
            failing = refused;
            let changing = Promise.resolve();
            await act(async () => { changing = change(); });
            await act(async () => chat.startNewChat());
            await act(async () => { go(); await changing; });
            expect(chat.messages).toEqual([]);
            expect(chat.activeConversationId).toBeNull();
            expect(chat.activeBranchId).toBeNull();
            expect(chat.historyUnsaved).toBe(false);
        });

        it('is saved without becoming the active one again when it was left meanwhile', async () => {
            const session = db.sessions.get(chat.activeConversationId!)!;
            const own = chat.activeBranchId!;
            const go = hold('chat_history_get_session', chat.activeConversationId!);
            let saving = Promise.resolve();
            await act(async () => { saving = chat.persistConversation([...chat.messages, ...said(5)]); });
            await act(async () => chat.switchBranch(null));
            await act(async () => { go(); await saving; });
            expect(session.active).toBeNull();
            expect(texts(session.branches.get(own)!)).toEqual(['text 1', 'text 2', 'text 5']);
        });

        it('is not opened when it cannot be read', async () => {
            const own = chat.activeBranchId!;
            await act(async () => chat.switchBranch(null));
            failing = 'chat_history_switch_branch';
            await act(async () => chat.switchBranch(own));
            expect(ids(chat.messages as Row[])).toEqual(['m1', 'm2']);
            expect(chat.activeBranchId).toBeNull();
        });

        it('comes back once more when a backup had restored what the user deleted', async () => {
            const own = chat.activeBranchId!;
            const session = db.sessions.get(chat.activeConversationId!)!;
            const rows = session.branches.get(own)!;
            await act(async () => chat.deleteBranch(own));
            session.branches.set(own, rows);
            await act(async () => chat.switchBranch(own));
            session.branches.clear();
            await next(5);
            expect(branch()).toEqual(['text 1', 'text 2', 'text 5']);
        });

        it('withholds from the next account what was said in it after it was made', async () => {
            const sentUnder = async (account: string) => texts(await accountHistory.of(chat.messages, Promise.resolve(account)));
            const own = chat.activeBranchId!;
            await sentUnder('A');
            await next(5);
            await act(async () => chat.switchBranch(null));
            expect(await sentUnder('C')).toEqual([]);
            await act(async () => chat.switchBranch(own));
            expect(texts(chat.messages)).toEqual(['text 1', 'text 2', 'text 5']);
            expect(await sentUnder('C')).toEqual([]);
        });

        it.each([['the main line', true], ['the first branch', false]])('keeps whole a second one made from %s', async (_, fromMain) => {
            const first = chat.activeBranchId!;
            await next(5);
            if (fromMain) await act(async () => chat.switchBranch(null));
            const second = await forkAt(1);
            await next(6);
            await act(async () => chat.switchBranch(first));
            expect(texts(chat.messages)).toEqual(['text 1', 'text 2', 'text 5']);
            await act(async () => chat.switchBranch(second));
            expect(texts(chat.messages)).toEqual(['text 1', 'text 2', 'text 6']);
            await act(async () => chat.deleteBranch(first));
            await act(async () => chat.switchBranch(second));
            expect(texts(chat.messages)).toEqual(['text 1', 'text 2', 'text 6']);
        });

        it('withholds from the next account what the one before said', async () => {
            const sentUnder = async (account: string) => texts(await accountHistory.of(chat.messages, Promise.resolve(account)));
            expect(await sentUnder('A')).toEqual(['text 1', 'text 2']);
            expect(await sentUnder('B')).toEqual([]);
            await forkAt(1);
            expect(await sentUnder('B')).toEqual([]);
        });

        it('keeps the server a transfer plan was reviewed for', async () => {
            reviewedPlans.set(chat.messages[1].id, { target: 7 });
            await forkAt(1);
            expect(reviewedPlans.get(chat.messages[1].id)).toEqual({ target: 7 });
        });

        it('keeps what is said while it is being made', async () => {
            await act(async () => {
                const made = chat.forkConversation(chat.messages[0].id);
                chat.setMessages((prev) => [...prev, ...said(8)]);
                await made;
            });
            expect(texts(chat.messages)).toEqual(['text 1', 'text 8']);
        });

        describe('and the list of the branches', () => {
            const offered = () => chat.conversations.find(({ id }) => id === chat.activeConversationId)?.branches?.map(({ id }) => id) ?? [];
            const inHistory = () => db.sessions.get(chat.activeConversationId!)!.branches;
            const readAgain = () => act(async () => chat.loadChatHistory(true));
            /** The app closed and opened, and the conversation chosen from the history. */
            const restart = async () => {
                const id = chat.activeConversationId!;
                await act(async () => root.unmount());
                root = createRoot(document.createElement('div'));
                await act(async () => root.render(createElement(Probe)));
                await act(async () => chat.loadChatHistory());
                await act(async () => chat.switchConversation(chat.conversations.find((one) => one.id === id) ?? { id, title: '', messages: [], createdAt: '', updatedAt: '', totalTokens: 0 }));
            };
            let first: string;
            let second: string;
            beforeEach(async () => {
                first = chat.activeBranchId!;
                await act(async () => chat.switchBranch(null));
                second = await forkAt(0);
            });

            it.each([['in the list', false], ['past the end of the list', true]])('offers them after a restart, with the main line (%s)', async (_, beyond) => {
                beyondTheList = beyond;
                await restart();
                expect(texts(chat.messages)).toEqual(['text 1']);
                expect(offered()).toEqual([first, second]);
                await readAgain();
                expect(offered()).toEqual([first, second]);
                await act(async () => chat.switchBranch(null));
                expect(texts(chat.messages)).toEqual(['text 1', 'text 2']);
            });

            it.each([['the list is', 'chat_history_list_sessions'], ['the branches of the one before are', 'chat_history_get_session']])('offers those of a conversation opened while %s read', async (_, slow) => {
                const conversation = chat.conversations[0];
                await act(async () => chat.startNewChat());
                await persist(said(7));
                const before = chat.activeConversationId;
                await act(async () => {
                    let go = () => {};
                    const wait = new Promise<void>((resolve) => { go = resolve; });
                    vi.mocked(invoke).mockImplementation((async (command: string, args: Record<string, unknown>) => {
                        const answer = await backend(command, args);
                        if (command === slow && (!args?.sessionId || args.sessionId === before)) await wait;
                        return answer;
                    }) as typeof invoke);
                    const reading = chat.loadChatHistory(true);
                    await Promise.resolve().then(() => {}).then(() => {});
                    await chat.switchConversation(conversation);
                    go();
                    await reading;
                });
                expect(offered()).toEqual([first, second]);
            });

            it('no longer offers one the backup does not have, once the list is read again', async () => {
                inHistory().delete(first);
                await readAgain();
                expect(offered()).toEqual([second]);
            });

            it('does not open one the backup does not have', async () => {
                inHistory().delete(first);
                await act(async () => chat.switchBranch(first));
                expect(chat.activeBranchId).toBe(second);
                expect(texts(chat.messages)).toEqual(['text 1']);
                expect(offered()).toEqual([second]);
            });

            it('offers again the open one, once a message put it back', async () => {
                inHistory().delete(second);
                await readAgain();
                expect(offered()).toEqual([first]);
                await next(5);
                expect(texts(inHistory().get(second))).toEqual(['text 1', 'text 5']);
                expect(offered()).toEqual([first, second]);
            });
        });

        it('does not bring back a branch the user deleted', async () => {
            const { persistConversation } = chat;
            await act(async () => { await Promise.all([chat.deleteBranch(chat.activeBranchId!), persistConversation([...chat.messages, ...said(5)])]); });
            expect(db.sessions.get(chat.activeConversationId!)!.branches.size).toBe(0);
            expect(chat.historyUnsaved).toBe(false);
        });
    });
});
