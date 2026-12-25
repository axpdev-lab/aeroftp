// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useState, useRef, useCallback, useLayoutEffect } from 'react';
import { pickSave } from '../../utils/pickPath';
import { writeTextFile } from '@tauri-apps/plugin-fs';
import { AIProviderType } from '../../types/ai';
import {
    Conversation, ConversationMessage,
    loadHistory, loadSession, createSession, saveMessage,
    updateSessionTitle, deleteSession as deleteSessionApi,
    createBranch as createBranchApi, switchBranch as switchBranchApi,
    deleteBranch as deleteBranchApi, saveBranchMessage,
    createConversation, BranchMessage,
    activeAccountKey, bulkRemovalCount, removedFromHistory,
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
    timestamp: m.timestamp.toISOString(),
    modelInfo: m.modelInfo,
    tokenInfo: m.tokenInfo,
});

const toBranchRow = (branchId: string, m: Message): BranchMessage => ({
    id: m.id,
    branch_id: branchId,
    role: m.role,
    content: m.content,
    tool_calls: null,
    thinking: null,
    tokens_in: m.tokenInfo?.inputTokens ?? 0,
    tokens_out: m.tokenInfo?.outputTokens ?? 0,
    // The column stays for existing databases; AeroFTP no longer estimates a cost.
    cost: 0,
    model: m.modelInfo?.modelName ?? null,
    created_at: m.timestamp.getTime(),
});

const titleOf = (msgs: Message[]) => msgs.find(m => m.role === 'user')?.content.slice(0, 60) || 'New Chat';

// The list comes without branches and ends after some conversations: puts in it
// the branches of `stored`, a conversation just read from the history.
const withBranchesOf = (stored: Conversation) => (list: Conversation[]): Conversation[] =>
    list.some(c => c.id === stored.id)
        ? list.map(c => (c.id === stored.id ? { ...c, branches: stored.branches } : c))
        : [...list, { ...stored, messages: [] }];

export function useAIChatConversations() {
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
    // Track whether title has been saved for current session
    const titleSavedRef = useRef(false);

    // The account that opened the conversation, and the bulk removals it has
    // outlived: what decides whether it may be put back in the history.
    const openedRef = useRef<{ id: string; account: Promise<string | null>; removals: number } | null>(null);
    const noteOpened = useCallback((id: string) => {
        openedRef.current = { id, account: activeAccountKey(), removals: bulkRemovalCount() };
    }, []);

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

    // An import replaces the history on disk under an open chat: the
    // conversation can be gone from it, or be there in an older, shorter copy.
    // Puts back what is on screen and not there. False when it did not.
    const putBack = useCallback(async (convId: string, branchId: string | null, msgs: Message[], saved: Map<string, string>, done: boolean): Promise<boolean> => {
        let stored = await loadSession(convId);
        const opened = openedRef.current?.id === convId ? openedRef.current : null;
        if (!stored) {
            if (done) return true;
            const account = await activeAccountKey();
            if (!opened || account === null || await opened.account !== account) return false;
            // Asked last, with no wait before the row is written.
            if (removedFromHistory(convId, opened.removals)) return false;
            const title = conversationsRef.current.find(c => c.id === convId)?.title ?? titleOf(msgs);
            await createSession(convId, title);
            stored = await loadSession(convId);
            if (!stored) return false;
        } else if (opened) {
            opened.removals = bulkRemovalCount();
        }

        let there: string[] = stored.messages.map(m => m.id);
        if (branchId) {
            const branch = conversationsRef.current.find(c => c.id === convId)?.branches?.find(b => b.id === branchId);
            if (!stored.branches?.some(b => b.id === branchId)) {
                if (!opened || removedFromHistory(branchId, opened.removals)) return false;
                const rows = msgs.map(m => toBranchRow(branchId, m));
                if (!await createBranchApi(convId, branchId, branch?.name ?? 'Branch 1', branch?.parentMessageId ?? msgs[0].id, rows)) return false;
                for (const m of msgs) saved.set(m.id, m.content);
                const now = await loadSession(convId);
                if (now) setConversations(withBranchesOf(now));
                return true;
            }
            // Reading a branch also makes it the active one: only while it is.
            if (activeBranchIdRef.current !== branchId) return done;
            there = (await switchBranchApi(convId, branchId)).map(m => m.id);
        } else if (there.length >= STORED_MESSAGES_LIMIT) {
            return done;
        }
        const known = new Set(there);
        for (const m of msgs) if (!known.has(m.id)) saved.delete(m.id);
        return saveChanged(convId, branchId, msgs, saved);
    }, [saveChanged]);

    // Save conversation after messages change: uses incremental per-message saves
    const persistConversation = useCallback(async (msgs: Message[]) => {
        if (msgs.length === 0) return;

        let convId = activeConversationIdRef.current;

        // Create new session if needed
        if (!convId) {
            const newConv = createConversation(msgs[0]?.content);
            convId = newConv.id;
            noteOpened(convId);
            setActiveConversationId(convId);
            activeConversationIdRef.current = convId;
            bindTokenUsage(newChatKeyRef.current, convId);
            titleSavedRef.current = false;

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

        const savedContent = savedMessageContentRef.current;
        if (msgs.some(m => savedContent.get(m.id) !== m.content)) {
            const done = await saveChanged(convId, activeBranchId, msgs, savedContent);
            const allThere = await putBack(convId, activeBranchId, msgs, savedContent, done);
            if (convId === activeConversationIdRef.current && (!activeBranchId || activeBranchId === activeBranchIdRef.current)) setHistoryUnsaved(!allThere);
        }

        // PERF-009: Only update title once per session
        if (!titleSavedRef.current) {
            const title = titleOf(msgs);
            const existingConv = conversationsRef.current.find(c => c.id === convId);
            if (existingConv && existingConv.title !== title) {
                await updateSessionTitle(convId, title);
            }
            titleSavedRef.current = true;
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
    }, [activeBranchId, noteOpened, putBack, saveChanged]);

    // The key this chat's token usage is counted under: its conversation id,
    // or, before the first save, the new chat's own key.
    const conversationUsageKey = useCallback(
        () => activeConversationIdRef.current ?? newChatKeyRef.current, [],
    );

    // New chat: resets messages and conversation ID.
    // Note: AIChat.tsx should wrap this to also clear pendingToolCalls.
    const startNewChat = useCallback(() => {
        newChatKeyRef.current = crypto.randomUUID();
        setMessages([]);
        setActiveConversationId(null);
        // At once: a save still under way is no longer of the open chat.
        activeConversationIdRef.current = null;
        setActiveBranchId(null);
        setHistoryUnsaved(false);
        savedMessageContentRef.current = new Map();
        titleSavedRef.current = false;
    }, []);

    // Switch conversation: loads full messages from SQLite
    const switchConversation = useCallback(async (conv: Conversation) => {
        setActiveConversationId(conv.id);
        // At once: the list can be read again while this one is.
        activeConversationIdRef.current = conv.id;
        setHistoryUnsaved(false);
        noteOpened(conv.id);
        titleSavedRef.current = true; // Already has a title

        // Load full session data from SQLite
        const fullSession = await loadSession(conv.id);
        if (fullSession) {
            const loadedMessages = fullSession.messages.map(m => ({
                ...m,
                timestamp: new Date(m.timestamp),
                modelInfo: m.modelInfo ? { ...m.modelInfo, providerType: m.modelInfo.providerType as AIProviderType } : undefined,
            }));

            setActiveBranchId(fullSession.activeBranchId || null);
            setConversations(withBranchesOf(fullSession));

            // BUG-012: If active branch, load branch messages from backend
            if (fullSession.activeBranchId) {
                const branchMsgs = await switchBranchApi(conv.id, fullSession.activeBranchId);
                if (branchMsgs.length > 0) {
                    const mapped = branchMsgs.map(m => ({
                        id: m.id,
                        role: m.role as 'user' | 'assistant',
                        content: m.content,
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
                    }));
                    setMessages(mapped);
                    savedMessageContentRef.current = new Map(mapped.map(m => [m.id, m.content]));
                } else {
                    setMessages(loadedMessages);
                    savedMessageContentRef.current = new Map(loadedMessages.map(m => [m.id, m.content]));
                }
            } else {
                setMessages(loadedMessages);
                savedMessageContentRef.current = new Map(loadedMessages.map(m => [m.id, m.content]));
            }
        } else {
            // Fallback: use what we have in-memory
            const fallbackMsgs = conv.messages.map(m => ({
                ...m,
                timestamp: new Date(m.timestamp),
                modelInfo: m.modelInfo ? { ...m.modelInfo, providerType: m.modelInfo.providerType as AIProviderType } : undefined,
            }));
            setMessages(fallbackMsgs);
            savedMessageContentRef.current = new Map(fallbackMsgs.map(m => [m.id, m.content]));
        }

        setShowHistory(false);
    }, [noteOpened]);

    // Delete conversation
    const handleDeleteConversation = useCallback(async (convId: string) => {
        await deleteSessionApi(convId);
        setConversations(prev => {
            const updated = prev.filter(c => c.id !== convId);
            conversationsRef.current = updated;
            return updated;
        });
        if (convId === activeConversationIdRef.current) {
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
                openId = activeConversationIdRef.current;
                open = openId ? await loadSession(openId) : null;
            } while (openId !== activeConversationIdRef.current);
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
        if (!activeConversationIdRef.current) return;

        const messageIdx = messagesRef.current.findIndex(m => m.id === messageId);
        if (messageIdx < 0) return;

        const branchId = `branch-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
        const branchName = `Branch ${(conversationsRef.current.find(c => c.id === activeConversationIdRef.current)?.branches?.length || 0) + 1}`;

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

        await createBranchApi(
            activeConversationIdRef.current,
            branchId,
            branchName,
            messageId,
            branchMessages,
        );

        // Update local state
        setActiveBranchId(branchId);
        savedMessageContentRef.current = new Map(sliced.map(m => [m.id, m.content]));
        // With what was said while the branch was being saved.
        setMessages(prev => [...sliced, ...prev.filter(m => !before.has(m.id))]);

        // Update conversations list with new branch
        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === activeConversationIdRef.current);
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
    }, []);

    // Switch between branches
    const switchBranch = useCallback(async (branchId: string | null) => {
        if (!activeConversationIdRef.current) return;

        if (branchId !== null) {
            // An import can have replaced the history since the list was read.
            const stored = await loadSession(activeConversationIdRef.current);
            if (stored) setConversations(withBranchesOf(stored));
            if (!stored?.branches?.some(b => b.id === branchId)) return;
        }

        const branchMsgs = await switchBranchApi(activeConversationIdRef.current, branchId);
        setActiveBranchId(branchId);
        setHistoryUnsaved(false);

        if (branchId === null) {
            // Switch to main: reload session messages
            const fullSession = await loadSession(activeConversationIdRef.current);
            if (fullSession) {
                setMessages(fullSession.messages.map(m => ({
                    ...m,
                    timestamp: new Date(m.timestamp),
                    modelInfo: m.modelInfo ? { ...m.modelInfo, providerType: m.modelInfo.providerType as AIProviderType } : undefined,
                })));
                savedMessageContentRef.current = new Map(fullSession.messages.map(m => [m.id, m.content]));
            }
        } else if (branchMsgs.length > 0) {
            // Switch to branch messages
            const mapped = branchMsgs.map(m => ({
                id: m.id,
                role: m.role as 'user' | 'assistant',
                content: m.content,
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
            }));
            setMessages(mapped);
            savedMessageContentRef.current = new Map(mapped.map(m => [m.id, m.content]));
        }

        // Update conversations list
        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === activeConversationIdRef.current);
            if (idx >= 0) {
                const updated = [...prev];
                updated[idx] = { ...updated[idx], activeBranchId: branchId ?? undefined };
                conversationsRef.current = updated;
                return updated;
            }
            return prev;
        });
    }, []);

    // Delete a branch
    const deleteBranch = useCallback(async (branchId: string) => {
        if (!activeConversationIdRef.current) return;

        await deleteBranchApi(activeConversationIdRef.current, branchId);

        if (activeBranchId === branchId) {
            // Switch back to main
            setActiveBranchId(null);
            activeBranchIdRef.current = null;
            setHistoryUnsaved(false);
            const fullSession = await loadSession(activeConversationIdRef.current);
            if (fullSession) {
                setMessages(fullSession.messages.map(m => ({
                    ...m,
                    timestamp: new Date(m.timestamp),
                    modelInfo: m.modelInfo ? { ...m.modelInfo, providerType: m.modelInfo.providerType as AIProviderType } : undefined,
                })));
                savedMessageContentRef.current = new Map(fullSession.messages.map(m => [m.id, m.content]));
            }
        }

        // Update conversations list
        setConversations(prev => {
            const idx = prev.findIndex(c => c.id === activeConversationIdRef.current);
            if (idx >= 0) {
                const updated = [...prev];
                const conv = updated[idx];
                updated[idx] = {
                    ...conv,
                    branches: (conv.branches || []).filter(b => b.id !== branchId),
                    activeBranchId: activeBranchId === branchId ? undefined : conv.activeBranchId,
                };
                conversationsRef.current = updated;
                return updated;
            }
            return prev;
        });
    }, [activeBranchId]);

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
