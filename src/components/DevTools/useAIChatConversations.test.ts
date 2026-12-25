// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { cleanupHistory, clearAllHistory } from '../../utils/chatHistory';
import type { Message } from './aiChatTypes';
import { accountHistory, reviewedPlans } from './aiChatTurnTarget';
import { useAIChatConversations } from './useAIChatConversations';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

/** `ai_chat.db` as the backend serves it: a message of a missing conversation is refused. */
interface Row { id: string; content: string }
interface Database { sessions: Map<string, { title: string; messages: Row[]; branches: Map<string, Row[]>; active?: string | null }> }
const empty = (): Database => ({ sessions: new Map() });
let db: Database;
let users: { id: number; createdAt: number; isActive: boolean }[];
let failing: string | null;
/** Whether the list of the conversations stops before this one, as it does after 200. */
let beyondTheList: boolean;

const upsert = (rows: Row[], { id, content }: Row) => {
    const row = rows.find((one) => one.id === id);
    if (row) row.content = content; else rows.push({ id, content });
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
        case 'chat_history_switch_branch':
            if (session) session.active = branchId;
            return session?.branches.get(branchId) ?? [];
        case 'chat_history_list_sessions':
            return beyondTheList ? [] : [...db.sessions].map(([one, { title: name }]) => ({ id: one, title: name, total_tokens: 0, created_at: 1, updated_at: 1 }));
        case 'chat_history_get_session':
            if (!session) throw new Error('Session not found');
            return {
                session: { id: sessionId, title: session.title, total_tokens: 0, created_at: 1, updated_at: 1 }, active_branch_id: session.active ?? null,
                messages: session.messages.map((row) => ({ ...row, session_id: sessionId, role: 'user', tokens_in: 0, tokens_out: 0, model: null, created_at: 1 })),
                branches: [...session.branches.keys()].map((branch) => ({ id: branch, name: branch, parent_message_id: 'm1', created_at: 1 })),
            };
        case 'chat_history_delete_branch': return void session?.branches.delete(branchId);
        case 'chat_history_delete_session': return void db.sessions.delete(sessionId);
        case 'chat_history_clear_all': return db.sessions.clear();
        case 'chat_history_cleanup': { const count = db.sessions.size; db.sessions.clear(); return count; }
        default: return null;
    }
};

const said = (...ids: number[]): Message[] => ids.map((id) => ({ id: `m${id}`, role: 'user', content: `text ${id}`, timestamp: new Date(id) }));
const ids = (rows?: Row[]) => rows?.map((row) => row.id);

describe('the open conversation and the history on disk', () => {
    let chat: ReturnType<typeof useAIChatConversations>;
    let root: Root;
    const Probe = () => { chat = useAIChatConversations(); return null; };
    const persist = (messages: Message[]) => act(async () => { chat.setMessages(messages); await chat.persistConversation(messages); });
    const stored = () => ids(db.sessions.get(chat.activeConversationId!)?.messages);

    beforeEach(async () => {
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
