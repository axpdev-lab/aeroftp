// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useState, useRef, useCallback, useEffect, useLayoutEffect, type SetStateAction } from 'react';
import { pickSave } from '../../utils/pickPath';
import { writeTextFile } from '@tauri-apps/plugin-fs';
import { AIProviderType } from '../../types/ai';
import {
    Conversation, ConversationMessage,
    loadHistory, loadSession, createSession, saveMessage,
    deleteSession as deleteSessionApi,
    createBranch as createBranchApi, switchBranch as switchBranchApi,
    deleteBranch as deleteBranchApi, saveBranchMessage,
    createConversation, BranchMessage, fromToolColumn, toToolColumn,
    activeAccountKey, bulkRemovalCount, deletedFromHistory, openedFromHistory, removedFromHistory,
} from '../../utils/chatHistory';
import { Message } from './aiChatTypes';
import { bindTokenUsage } from './aiChatTokenUsage';
import { accountHistory, reviewedPlans } from './aiChatTurnTarget';

// `chat_history_get_session` answers this many messages at most.
const STORED_MESSAGES_LIMIT = 2000;

const toStored = (m: Message): ConversationMessage => ({
    id: m.id,
    role: m.role,
    content: m.content,
    toolName: m.toolName,
    refusedTools: m.refusedTools,
    stoppedTools: m.stoppedTools,
    timestamp: m.timestamp.toISOString(),
    modelInfo: m.modelInfo,
    tokenInfo: m.tokenInfo,
});

const toBranchRow = (branchId: string, m: Message): BranchMessage => ({
    id: m.id,
    branch_id: branchId,
    role: m.role,
    content: m.content,
    tool_calls: toToolColumn(m),
    thinking: null,
    tokens_in: m.tokenInfo?.inputTokens ?? 0,
    tokens_out: m.tokenInfo?.outputTokens ?? 0,
    // The column stays for existing databases; AeroFTP no longer estimates a cost.
    cost: 0,
    model: m.modelInfo?.modelName ?? null,
    created_at: m.timestamp.getTime(),
});

const fromStored = (m: ConversationMessage): Message => ({
    ...m,
    timestamp: new Date(m.timestamp),
    modelInfo: m.modelInfo ? { ...m.modelInfo, providerType: m.modelInfo.providerType as AIProviderType } : undefined,
});

const fromBranchRow = (m: BranchMessage): Message => ({
    id: m.id,
    role: m.role as 'user' | 'assistant',
    content: m.content,
    ...fromToolColumn(m.tool_calls),
    timestamp: new Date(m.created_at),
    modelInfo: m.model ? {
        modelName: m.model,
        providerName: '',
        providerType: '' as AIProviderType,
    } : undefined,
    tokenInfo: (m.tokens_in > 0 || m.tokens_out > 0) ? {
        inputTokens: m.tokens_in,
        outputTokens: m.tokens_out,
        totalTokens: m.tokens_in + m.tokens_out,
    } : undefined,
});

const titleOf = (msgs: Message[]) => msgs.find(m => m.role === 'user')?.content.slice(0, 60) || 'New Chat';

// The list comes without branches and ends after some conversations: puts in it
// the branches of `stored`, a conversation just read from the history.
const withBranchesOf = (stored: Conversation) => (list: Conversation[]): Conversation[] =>
    list.some(c => c.id === stored.id)
        ? list.map(c => (c.id === stored.id ? { ...c, branches: stored.branches } : c))
        : [...list, { ...stored, messages: [] }];

const asRead = (messages: Message[]) => messages;

/** The open conversation: the account that opened it, and the bulk removals and the number of messages it was last seen at in the history. */
interface Opened { id: string; account: Promise<string | null>; removals: number; count: number }
const opens = (id: string): Opened => ({ id, account: activeAccountKey(), removals: bulkRemovalCount(), count: 0 });

/** `complete` adds to messages read from the history what the app has learnt of them since. */
export function useAIChatConversations(complete: (messages: Message[]) => Message[] = asRead) {
    const completeRef = useRef(complete);
    useLayoutEffect(() => { completeRef.current = complete; });
    const [messages, setMessages] = useState<Message[]>([]);
    const [conversations, setConversations] = useState<Conversation[]>([]);
    const [activeConversationId, setActiveConversationId] = useState<string | null>(null);
    const [showHistory, setShowHistory] = useState(false);
    const [showExportMenu, setShowExportMenu] = useState(false);
    const [expandedMessages, setExpandedMessages] = useState<Set<string>>(new Set());
    const [activeBranchId, setActiveBranchId] = useState<string | null>(null);
    // Some message of the open conversation is not in the history on disk.
    const [historyUnsaved, setHistoryUnsaved] = useState(false);

    const historyLoadedRef = useRef(false);
    const messagesRef = useRef(messages);
    useLayoutEffect(() => { messagesRef.current = messages; }, [messages]);
    const conversationsRef = useRef(conversations);
    useLayoutEffect(() => { conversationsRef.current = conversations; });
    const activeBranchIdRef = useRef(activeBranchId);
    useLayoutEffect(() => { activeBranchIdRef.current = activeBranchId; });
    const activeConversationIdRef = useRef(activeConversationId);
    useLayoutEffect(() => { activeConversationIdRef.current = activeConversationId; });
    // The key a new chat counts its tokens under until the save gives it an id.
    const newChatKeyRef = useRef<string>(crypto.randomUUID());
    // BUG-007: Track saved content per message ID to detect streaming updates
    const savedMessageContentRef = useRef<Map<string, string>>(new Map());

    // What decides whether the open conversation may be put back in the history.
    const openedRef = useRef<Opened | null>(null);
    // What the user asked for last. It can still be being read: until it is on
    // screen the messages, their conversation and their branch are the ones
    // before, and it is not shown any more once something else is asked for.
    const askedRef = useRef<{ id: string | null }>({ id: null });

    // Puts other messages on screen, together with where they are kept.
    // `onScreen` when not all of them are in the history yet.
    const show = useCallback((convId: string, branchId: string | null, stored: Message[], onScreen: SetStateAction<Message[]> = stored) => {
        accountHistory.left(messagesRef.current);
        setActiveConversationId(convId);
        setActiveBranchId(branchId);
        // What this changes is not in `stored`, so the next save writes it.
        setMessages(prev => completeRef.current(typeof onScreen === 'function' ? onScreen(prev) : onScreen));
        setHistoryUnsaved(false);
        savedMessageContentRef.current = new Map(stored.map(m => [m.id, m.content]));
    }, []);
    useEffect(() => () => accountHistory.left(messagesRef.current), []);

    // Saves what is new or changed since its last save (BUG-007: streaming). A
    // message counts as saved only once it is: the next save tries it again.
    const saveChanged = useCallback(async (convId: string, branchId: string | null, msgs: Message[], saved: Map<string, string>) => {
        let done = true;
        for (const m of msgs) {
            if (saved.get(m.id) === m.content) continue;
            const ok = branchId
                ? await saveBranchMessage(branchId, toStored(m))
                : await saveMessage(convId, toStored(m), m.modelInfo?.providerType, m.modelInfo?.modelName);
            if (ok) saved.set(m.id, m.content); else done = false;
        }
        return done;
    }, []);

    // Saves the open chat. An import replaces the history on disk under it: the
    // conversation can be gone from it, or be there in an older copy, with fewer
    // messages or an answer cut short. What was saved and is not there any more
    // is put back, only under the account that opened the chat. False when some
    // message is not in the history.
    const saveChat = useCallback(async (opened: Opened, branchId: string | null, msgs: Message[], saved: Map<string, string>): Promise<boolean> => {
        const convId = opened.id;
        if (branchId && deletedFromHistory(branchId)) return true;
        const sameAccount = async () => {
            const account = await activeAccountKey();
            return account !== null && await opened.account === account;
        };
        const before = new Map(saved);
        const removals = bulkRemovalCount();
        let stored = await loadSession(convId);
        if (stored) {
            opened.removals = removals;
        } else {
            // Not readable, or gone: nothing is saved in one that is gone.
            if (await saveChanged(convId, branchId, msgs, saved)) return true;
            // Asked last, with no wait before the row is written.
            if (!await sameAccount() || removedFromHistory(convId, opened.removals)) return false;
            const title = conversationsRef.current.find(c => c.id === convId)?.title ?? titleOf(msgs);
            await createSession(convId, title);
            stored = await loadSession(convId);
            if (!stored) return false;
        }

        let rows: { id: string; content: string }[] = stored.messages;
        // The first ones only, when they are too many for one answer: that some
        // of the others are gone shows from how many there are.
        let allRead = true;
        if (branchId) {
            if (!stored.branches?.some(b => b.id === branchId)) {
                if (!await sameAccount() || removedFromHistory(branchId, opened.removals)) return false;
                const branch = conversationsRef.current.find(c => c.id === convId)?.branches?.find(b => b.id === branchId);
                if (!await createBranchApi(convId, branchId, branch?.name ?? 'Branch 1', branch?.parentMessageId ?? msgs[0].id, msgs.map(m => toBranchRow(branchId, m)))) return false;
                for (const m of msgs) saved.set(m.id, m.content);
                const now = await loadSession(convId);
                if (now) setConversations(withBranchesOf(now));
                return true;
            }
            // Reading a branch also makes it the active one: only while it is.
            if (activeConversationIdRef.current !== convId || activeBranchIdRef.current !== branchId) return saveChanged(convId, branchId, msgs, saved);
            rows = await switchBranchApi(convId, branchId);
        } else {
            allRead = rows.length < STORED_MESSAGES_LIMIT || (stored.messageCount ?? 0) < opened.count;
        }
        const there = new Map(rows.map(m => [m.id, m.content]));
        const lost = msgs.filter(m => before.has(m.id) && (there.has(m.id) || allRead) && there.get(m.id) !== before.get(m.id));
        if (lost.length > 0 && !await sameAccount()) return false;
        for (const m of lost) saved.delete(m.id);
        const done = await saveChanged(convId, branchId, msgs, saved);
        if (!branchId) opened.count = (stored.messageCount ?? 0) + msgs.filter(m => !there.has(m.id) && (allRead || !before.has(m.id)) && saved.has(m.id)).length;
        return done;
    }, [saveChanged]);

    // Save conversation after messages change: uses incremental per-message saves
    const persistConversation = useCallback(async (msgs: Message[]) => {
        if (msgs.length === 0) return;

        // Where these messages are kept, read when they are saved: the panel saves
        // once more as it closes, from its first render.
        let convId = activeConversationIdRef.current;
        let opened = openedRef.current;
        const branchId = activeBranchIdRef.current;
        // At once too: another chat can take the place of this one before it is saved.
        const savedContent = savedMessageContentRef.current;

        // Create new session if needed
        if (!convId) {
            const newConv = createConversation(msgs[0]?.content);
            convId = newConv.id;
            opened = openedRef.current = opens(convId);
            if (askedRef.current.id === null) askedRef.current.id = convId;
            setActiveConversationId(convId);
            activeConversationIdRef.current = convId;
            bindTokenUsage(newChatKeyRef.current, convId);

            const title = titleOf(msgs);
            await createSession(
                convId,
                title,
                msgs.find(m => m.modelInfo)?.modelInfo?.providerType,
                msgs.find(m => m.modelInfo)?.modelInfo?.modelName,
            );

            // Add to conversations list
            setConversations(prev => {
                const updated = [{ ...newConv, title, messages: [] }, ...prev];
                conversationsRef.current = updated;
                return updated;
            });
        }

        // Another conversation is taking its place on the screen right now: what
        // is saved and who opened it are already those of the other.
        if (opened?.id !== convId) return;
        if (msgs.some(m => savedContent.get(m.id) !== m.content)) {
            const allThere = await saveChat(opened, branchId, msgs, savedContent);
            if (convId === activeConversationIdRef.current && branchId === activeBranchIdRef.current) setHistoryUnsaved(!allThere);
        }

        // Update local conversations list
        const totalTokens = msgs.reduce((sum, m) => sum + (m.tokenInfo?.totalTokens || 0), 0);
        const title = titleOf(msgs);

        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === convId);
            if (idx >= 0) {
                const updated = [...prev];
                updated[idx] = {
                    ...updated[idx],
                    title,
                    updatedAt: new Date().toISOString(),
                    totalTokens,
                };
                conversationsRef.current = updated;
                return updated;
            }
            return prev;
        });
    }, [saveChat]);

    // Saves what was said since the last save, before other messages take its
    // place: an answer under way as far as it came. Again when more was said
    // while `read` was reading them, unless something else was asked for since.
    const saveThen = useCallback(async <T,>(read: () => Promise<T>): Promise<T> => {
        const asked = askedRef.current;
        for (;;) {
            const onScreen = messagesRef.current;
            await persistConversation(onScreen);
            const result = await read();
            if (messagesRef.current === onScreen || askedRef.current !== asked) return result;
        }
    }, [persistConversation]);

    // The key this chat's token usage is counted under: its conversation id,
    // or, before the first save, the new chat's own key.
    const conversationUsageKey = useCallback(
        () => activeConversationIdRef.current ?? newChatKeyRef.current, [],
    );

    // New chat: resets messages and conversation ID.
    // Note: AIChat.tsx should wrap this to also clear pendingToolCalls.
    const startNewChat = useCallback(() => {
        void persistConversation(messagesRef.current);
        newChatKeyRef.current = crypto.randomUUID();
        askedRef.current = { id: null };
        accountHistory.left(messagesRef.current);
        setMessages([]);
        setActiveConversationId(null);
        // At once: a save still under way is no longer of the open chat.
        activeConversationIdRef.current = null;
        setActiveBranchId(null);
        setHistoryUnsaved(false);
        savedMessageContentRef.current = new Map();
    }, [persistConversation]);

    // Switch conversation: loads full messages from SQLite
    const switchConversation = useCallback(async (conv: Conversation) => {
        const asked = askedRef.current = { id: conv.id };
        const opened = opens(conv.id);

        const { fullSession, activeId, branchMsgs } = await saveThen(async () => {
            const fullSession = await loadSession(conv.id);
            // BUG-012: If active branch, load branch messages from backend. Only one of
            // its own: an earlier version could leave there one of another conversation.
            const activeId = fullSession?.branches?.find(b => b.id === fullSession.activeBranchId)?.id;
            return { fullSession, activeId, branchMsgs: activeId ? await switchBranchApi(conv.id, activeId) : [] };
        });
        if (askedRef.current !== asked) return;

        openedRef.current = opened;
        if (fullSession) {
            opened.count = fullSession.messageCount ?? 0;
            openedFromHistory(conv.id, ...(fullSession.branches ?? []).map(b => b.id));
            setConversations(withBranchesOf(fullSession));
        }
        if (activeId && branchMsgs.length > 0) show(conv.id, activeId, branchMsgs.map(fromBranchRow));
        // Fallback: use what we have in-memory
        else show(conv.id, null, (fullSession ?? conv).messages.map(fromStored));

        setShowHistory(false);
    }, [show, saveThen]);

    // Delete conversation
    const handleDeleteConversation = useCallback(async (convId: string) => {
        await deleteSessionApi(convId);
        setConversations(prev => {
            const updated = prev.filter(c => c.id !== convId);
            conversationsRef.current = updated;
            return updated;
        });
        if (convId === askedRef.current.id) {
            startNewChat();
        }
    }, [startNewChat]);

    // BUG-010/PERF-010: Support force reload after cleanup/delete
    const loadChatHistory = useCallback(async (force = false) => {
        if (historyLoadedRef.current && !force) return;
        try {
            const history = await loadHistory();
            // The open conversation shows its branches: as they are now in the
            // history, which an import can have replaced. Another one can be
            // opened meanwhile.
            let openId: string | null;
            let open: Conversation | null;
            do {
                openId = askedRef.current.id;
                open = openId ? await loadSession(openId) : null;
            } while (openId !== askedRef.current.id);
            const listed = open ? withBranchesOf(open)(history) : history;
            setConversations(listed);
            conversationsRef.current = listed;

            // No conversation is reopened on its own: AeroAgent starts on a new
            // chat, and earlier ones stay one click away in the history.
            historyLoadedRef.current = true;
        } catch {
            // Don't set historyLoadedRef on error so retry is possible
        }
    }, []);

    // Export conversation
    const exportConversation = useCallback(async (format: 'markdown' | 'json') => {
        setShowExportMenu(false);
        if (messages.length === 0) return;

        try {
            const timestamp = new Date().toISOString().slice(0, 10);
            const title = conversationsRef.current.find(c => c.id === activeConversationIdRef.current)?.title || 'AeroAgent Chat';

            if (format === 'markdown') {
                const lines: string[] = [
                    `# ${title}`,
                    `*Exported on ${new Date().toLocaleString()}*`,
                    '',
                ];
                for (const msg of messages) {
                    const role = msg.role === 'user' ? 'User' : 'AeroAgent';
                    const modelTag = msg.modelInfo ? ` *(${msg.modelInfo.modelName})*` : '';
                    lines.push(`### ${role}${modelTag}`);
                    lines.push(msg.content);
                    if (msg.tokenInfo?.totalTokens) lines.push(`> ${msg.tokenInfo.totalTokens} tokens`);
                    lines.push('');
                }
                lines.push('---');
                lines.push('*Exported from AeroFTP AeroAgent*');

                const filePath = await pickSave({
                    defaultPath: `aerochat-${timestamp}.md`,
                    filters: [{ name: 'Markdown', extensions: ['md'] }],
                });
                if (filePath) {
                    await writeTextFile(filePath, lines.join('\n'));
                }
            } else {
                const conv = conversationsRef.current.find(c => c.id === activeConversationIdRef.current);
                const exportData = {
                    title,
                    exportedAt: new Date().toISOString(),
                    messageCount: messages.length,
                    totalTokens: messages.reduce((sum, m) => sum + (m.tokenInfo?.totalTokens || 0), 0),
                    messages: messages.map(m => ({
                        role: m.role,
                        content: m.content,
                        timestamp: m.timestamp.toISOString(),
                        modelInfo: m.modelInfo || null,
                        tokenInfo: m.tokenInfo || null,
                    })),
                    metadata: conv ? {
                        conversationId: conv.id,
                        createdAt: conv.createdAt,
                        updatedAt: conv.updatedAt,
                    } : null,
                };

                const filePath = await pickSave({
                    defaultPath: `aerochat-${timestamp}.json`,
                    filters: [{ name: 'JSON', extensions: ['json'] }],
                });
                if (filePath) {
                    await writeTextFile(filePath, JSON.stringify(exportData, null, 2));
                }
            }
        } catch {
            // Dialog cancelled or write error: silent
        }
    }, [messages]);

    // Fork conversation at a specific message
    const forkConversation = useCallback(async (messageId: string) => {
        const asked = askedRef.current = { id: activeConversationIdRef.current };
        await saveThen(async () => {});
        const convId = activeConversationIdRef.current;
        if (!convId) return;

        const messageIdx = messagesRef.current.findIndex(m => m.id === messageId);
        if (messageIdx < 0) return;

        const branchId = `branch-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
        const branchName = `Branch ${(conversationsRef.current.find(c => c.id === convId)?.branches?.length || 0) + 1}`;

        // Messages up to fork point, as copies with ids of their own: the rows of
        // all branches share one table, so with the same id a second branch would
        // not get them. What goes by the id of a message follows the copy.
        const before = new Set(messagesRef.current.map(m => m.id));
        const sliced = messagesRef.current.slice(0, messageIdx + 1).map(m => {
            const id = crypto.randomUUID();
            accountHistory.copied(m.id, id);
            const reviewedFor = reviewedPlans.get(m.id);
            if (reviewedFor) reviewedPlans.set(id, reviewedFor);
            return { ...m, id };
        });
        const branchMessages: BranchMessage[] = sliced.map(m => toBranchRow(branchId, m));

        const created = await createBranchApi(convId, branchId, branchName, messageId, branchMessages);
        if (!created) {
            // The chat stays whole on screen, and says that this was not saved.
            if (askedRef.current === asked) setHistoryUnsaved(true);
            return;
        }

        // With what was said while the branch was being saved.
        if (askedRef.current === asked) show(convId, branchId, sliced, prev => [...sliced, ...prev.filter(m => !before.has(m.id))]);

        // Update conversations list with new branch
        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === convId);
            if (idx >= 0) {
                const updated = [...prev];
                const conv = updated[idx];
                updated[idx] = {
                    ...conv,
                    branches: [...(conv.branches || []), {
                        id: branchId,
                        name: branchName,
                        parentMessageId: messageId,
                        messages: [],
                        createdAt: new Date().toISOString(),
                    }],
                    activeBranchId: branchId,
                };
                conversationsRef.current = updated;
                return updated;
            }
            return prev;
        });
    }, [show, saveThen]);

    // Switch between branches
    const switchBranch = useCallback(async (branchId: string | null) => {
        const convId = activeConversationIdRef.current;
        if (!convId) return;
        const asked = askedRef.current = { id: convId };

        // An import can have replaced the history since the list was read.
        const { stored, branchMsgs } = await saveThen(async () => {
            const stored = await loadSession(convId);
            const there = stored && (branchId === null || stored.branches?.some(b => b.id === branchId));
            return { stored, branchMsgs: there && askedRef.current === asked ? await switchBranchApi(convId, branchId) : null };
        });
        if (askedRef.current !== asked || !stored) return;
        setConversations(withBranchesOf(stored));
        if (!branchMsgs) return;
        if (branchId === null) {
            show(convId, null, stored.messages.map(fromStored));
        } else {
            // A branch has at least the message it was made from: it was not read.
            if (branchMsgs.length === 0) return;
            openedFromHistory(branchId);
            show(convId, branchId, branchMsgs.map(fromBranchRow));
        }

        // Update conversations list
        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === convId);
            if (idx >= 0) {
                const updated = [...prev];
                updated[idx] = { ...updated[idx], activeBranchId: branchId ?? undefined };
                conversationsRef.current = updated;
                return updated;
            }
            return prev;
        });
    }, [show, saveThen]);

    // Delete a branch
    const deleteBranch = useCallback(async (branchId: string) => {
        const convId = activeConversationIdRef.current;
        if (!convId) return;
        const wasOpen = activeBranchIdRef.current === branchId;
        const asked = askedRef.current = wasOpen ? { id: convId } : askedRef.current;

        await deleteBranchApi(convId, branchId);

        if (wasOpen) {
            // Switch back to main
            const fullSession = await loadSession(convId);
            if (askedRef.current === asked) show(convId, null, (fullSession?.messages ?? []).map(fromStored));
        }

        // Update conversations list
        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === convId);
            if (idx >= 0) {
                const updated = [...prev];
                const conv = updated[idx];
                updated[idx] = {
                    ...conv,
                    branches: (conv.branches || []).filter(b => b.id !== branchId),
                    activeBranchId: wasOpen ? undefined : conv.activeBranchId,
                };
                conversationsRef.current = updated;
                return updated;
            }
            return prev;
        });
    }, [show]);

    return {
        messages, setMessages,
        conversations, setConversations,
        activeConversationId, setActiveConversationId,
        showHistory, setShowHistory,
        showExportMenu, setShowExportMenu,
        expandedMessages, setExpandedMessages,
        activeBranchId, setActiveBranchId,
        historyUnsaved,
        messagesRef, conversationsRef,
        persistConversation,
        startNewChat, switchConversation, handleDeleteConversation,
        forkConversation, switchBranch, deleteBranch,
        loadChatHistory,
        exportConversation,
        conversationUsageKey,
    };
}
