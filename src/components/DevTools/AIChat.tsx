// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useState, useRef, useEffect, useCallback, useMemo, useLayoutEffect } from 'react';
import { Send, Bot, Sparkles, Mic, MicOff, ChevronDown, Trash2, MessageSquare, ImageIcon, X, ShieldAlert, AlertTriangle, FolderOpen, FileCode, Search, Archive, Terminal, Shield, RefreshCw, Brain, Eye, Key, Settings, Upload, Download, Square } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { createTauriListener, useTauriListener } from '../../hooks/useTauriListener';
import { GeminiIcon, OpenAIIcon, AnthropicIcon, XAIIcon, OpenRouterIcon, OllamaIcon, KimiIcon, AlibabaModelStudioIcon, DeepSeekIcon, MistralIcon, GroqIcon, PerplexityIcon, CohereIcon, TogetherIcon, AI21Icon, CerebrasIcon, SambaNovaIcon, FireworksIcon, NvidiaIcon, ZaiIcon, HyperbolicIcon, NovitaIcon, YiIcon, KiloIcon, NeonIcon, BedrockIcon } from './AIIcons';
import { AISettingsPanel } from '../AISettings';
import { AISettings, AIProviderType } from '../../types/ai';
import { resolveModelContext, shouldUseOpenAIResponses } from '../../types/aiModelRegistry';
import { reconcileProviderModels, reconcileProviderNames, resolveProviderModel } from '../../types/aiModelDiscovery';
import { AEROAGENT_VERSION } from '../../utils/aeroagentVersion';
import { AgentToolCall, isSafeTool, getToolByName } from '../../types/tools';
import { PluginManifest } from '../../types/plugins';
import { ToolApproval } from './ToolApproval';
import { BatchToolApproval } from './BatchToolApproval';
import { type Conversation, cleanupHistory, loadSession } from '../../utils/chatHistory';
import { onVaultReady, secureGetWithFallback } from '../../utils/secureStorage';
import { loadSavedServerProfiles, PROFILES_CHANGED_EVENT } from '../../utils/serverProfileStore';
import { isTargetChangedRefusal } from '../../utils/targetChanged';
import { sendTerminalCommand } from './terminalCommands';
import { useTranslation } from '../../i18n';
import { logger } from '../../utils/logger';
import { Message, AIChatProps, SelectedModel, MAX_IMAGES, MUTATION_TOOLS, AgentMode, AGENT_MODE_MAX_STEPS, TransferPlan, TransferPlanOperation, TransferPlanResultData, CodingPatchResultData, CodingCheckpointRestoreResultData, CodingGitResultData, CodingRunCheckResultData, CodingGitHistoryResultData, CodingVerifyResultData, CodingDiagnosticsResultData, CodingSearchResultData } from './aiChatTypes';
import { checkRateLimit, recordRequest, withRetry, estimateTokens, buildMessageWindow, EARLIER_TURNS_GUIDE, detectTaskType, parseToolCalls, formatToolResult, formatProviderError, failedReply, streamFailure, isFailoverWorthy } from './aiChatUtils';
import { resolveRoutedModels } from './aiChatModelRouting';
import { contextWindowForReply, fitMaxTokens, promptChars, resolveMaxTokens } from './aiChatMaxTokens';
import { joinToolOutcomes, resultReportsFailure, safeToolError, signInRefused, stepFailed, stoppedWaiting, TOOL_CANCELLED, TOOL_DENIED, TOOL_TARGET_CHANGED, ToolDeniedError, toolErrorText, toolFailed, toolRan, type ToolOutcome } from './aiChatToolOutcome';
import { redactCredentials } from '../../utils/redactSensitive';
import { acceptsTextToolCalls, appendAssistantTurn, appendToolResult, assertToolResultsComplete, hasStructuredTurn, nativeTurnMatches, requiresNativeTurn, type NativeTurn } from './aiChatNativeTurn';
import { createChatRequests } from './aiChatCancellableChat';
import { accountHistory, createTurnTargets, reviewedPlans } from './aiChatTurnTarget';
import { analyzeToolError } from './aiChatToolRetry';
import { buildExecutionLevels, executePipeline } from './aiChatToolPipeline';
import { createToolRuns, keepLateOutcome, stoppedToolsMessage, withKeptOutcomes, withLateOutcome } from './aiChatStoppedTools';
import { toolOutputBelongsToActiveTurn } from './aiChatToolOutput';
import { ToolMacro, resolveMacroSteps, DEFAULT_MACROS, MAX_TOTAL_MACRO_STEPS, createMacroStepCounter, MacroStepCounter } from './aiChatToolMacros';
import { buildToolRegistry, resolveRegisteredTool, resolveMacroStep, ToolExposure, TOOL_EXPOSURE_GUIDE, assertToolExecutionCurrent, recordToolDispatch, type McpServerSnapshot } from './aiChatToolRegistry';
import { MCP_SERVERS_CHANGED, mcpSnapshotLoader, notifyMcpServersChanged, runMcpTool } from './aiChatMcp';
import { describeMcpError } from '../AISettings/mcpErrors';
import { validateToolArgs } from './aiChatToolValidation';
import { addTokenInfo, computeTokenInfo } from './aiChatTokenInfo';
import { streamTimeoutSecs, watchSilence } from './aiChatStreamTimeout';
import { delegationCardEntries } from './aiChatDelegationCards';
import { useAIChatImages } from './useAIChatImages';
import { useAIChatConversations } from './useAIChatConversations';
import { Checkbox } from '../ui/Checkbox';
import { useAgentMemory } from './useAgentMemory';
import { buildContextBlock, buildSystemPrompt } from './aiChatSystemPrompt';
import { getParameterPreset } from './aiProviderProfiles';
import { detectProjectContext, invalidateProjectCache, fetchFileImports, fetchGitContext } from './aiChatProjectContext';
import { invalidateCodingRulesCache } from './aiChatRules';
import { extractContextMentionCandidates } from './aiChatMentions';
import { formatSmartContextForPrompt, determineBudgetMode } from './aiChatSmartContext';
import { buildCodingPlanPromptBlock, buildCodingWorkspaceContext, buildSmartContextForWorkspace, resolveAgentPromptProfile, workspaceToSystemPromptContext } from './aiChatCodingWorkspace';
import { normalizeCodingPatchResult } from './aiChatCodingPatch';
import { normalizeCodingCheckpointRestoreResult } from './aiChatCodingCheckpointRestore';
import { isCodingGitToolName, normalizeCodingGitResult } from './aiChatCodingGit';
import { normalizeCodingRunCheckResult, normalizeCodingVerifyResult } from './aiChatCodingChecks';
import { normalizeCodingDiagnosticsResult } from './aiChatCodingDiagnostics';
import { normalizeCodingSearchResult } from './aiChatCodingSearch';
import { isCodingGitHistoryToolName, normalizeCodingGitHistoryResult } from './aiChatCodingGitHistory';
import { TokenBudgetIndicator, type TokenBudgetData } from './TokenBudgetIndicator';
import { BranchSelector } from './ConversationBranch';
import type { ProjectContext } from '../../types/contextIntelligence';
import { AIChatHeader } from './AIChatHeader';
import { DEFAULT_TEMPLATES, resolveTemplate } from './aiChatPromptTemplates';
import type { PromptTemplate } from './aiChatPromptTemplates';
import PromptTemplateSelector from './PromptTemplateSelector';
import { ChatSearchOverlay } from './ChatSearchOverlay';
import { ChatMessageRow } from './ChatMessageRow';
import { ChatHistoryManager } from './ChatHistoryManager';
import { useKeyboardShortcuts, getDefaultShortcuts } from './useKeyboardShortcuts';
import { conversationTokenUsage, recordTokenUsage, subscribeTokenUsage } from './aiChatTokenUsage';
import { copyText } from '../../utils/clipboard';

/** Maximum autonomous steps: now driven by AGENT_MODE_MAX_STEPS */

/** 3×3 grid-dots animated spinner */
const GridSpinner: React.FC<{ size?: number; className?: string }> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 105 105" xmlns="http://www.w3.org/2000/svg" fill="currentColor" width={size} height={size} className={className}>
        <circle cx="12.5" cy="12.5" r="12.5"><animate attributeName="fill-opacity" begin="0s" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="12.5" cy="52.5" r="12.5"><animate attributeName="fill-opacity" begin="100ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="52.5" cy="12.5" r="12.5"><animate attributeName="fill-opacity" begin="300ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="52.5" cy="52.5" r="12.5"><animate attributeName="fill-opacity" begin="600ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="92.5" cy="12.5" r="12.5"><animate attributeName="fill-opacity" begin="800ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="92.5" cy="52.5" r="12.5"><animate attributeName="fill-opacity" begin="400ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="12.5" cy="92.5" r="12.5"><animate attributeName="fill-opacity" begin="200ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="52.5" cy="92.5" r="12.5"><animate attributeName="fill-opacity" begin="500ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
        <circle cx="92.5" cy="92.5" r="12.5"><animate attributeName="fill-opacity" begin="700ms" dur="1s" values="1;.2;1" calcMode="linear" repeatCount="indefinite"/></circle>
    </svg>
);

const VOICE_SAMPLE_RATE = 16000;

type SpeechModelStatus = {
    available: boolean;
    modelName: string;
    modelPath: string;
    modelSizeBytes?: number | null;
    downloadUrl: string;
};

type SpeechTranscriptionResult = {
    text: string;
    language?: string | null;
    durationMs: number;
    modelName: string;
};

type BackendApprovalPreparation = {
    approvalRequired: boolean;
    requestId?: string | null;
    allowSessionGrant: boolean;
};

type BackendApprovalGrant = {
    approved: boolean;
    grantId?: string | null;
};

type DelegationEvent = {
    runId: string;
    childId?: string | null;
    sequence: number;
    status: 'queued' | 'running' | 'completed' | 'failed' | 'cancelled' | 'budget_exhausted';
};

type DelegationObservation = { tool: string; root_id?: string | null; profile_id?: string | null; path: string; size?: number | null; truncated?: boolean | null };
type DelegationWorker = { runId: string; childId: string; profileId?: string | null; summary: string; observations?: DelegationObservation[] };
type DelegatedRemoteProfile = { id: string; name: string; root: string };
type DelegationResult = {
    answer: string;
    workers: DelegationWorker[];
    inputTokens: number;
    outputTokens: number;
    terminal: 'completed';
};

type DelegationView = {
    requestId: string;
    root: string;
    remoteProfiles: DelegatedRemoteProfile[];
    status: 'running' | 'cancelling' | 'completed' | 'failed' | 'cancelled';
    events: DelegationEvent[];
    workers: DelegationWorker[];
};

type ExecuteToolOptions = {
    rememberForSession?: boolean;
    panelApproved?: boolean;
    turnScope?: string;
    macroState?: { failed: boolean };
    /** Called as the backend is asked to run the tool, with every check and approval behind it. */
    onStart?: () => void;
};

type VoiceCaptureRefs = {
    stream: MediaStream | null;
    audioContext: AudioContext | null;
    source: MediaStreamAudioSourceNode | null;
    processor: ScriptProcessorNode | null;
    sink: GainNode | null;
    sampleRate: number;
};

const mergeAudioChunks = (chunks: Float32Array[]): Float32Array => {
    const totalLength = chunks.reduce((sum, chunk) => sum + chunk.length, 0);
    const merged = new Float32Array(totalLength);
    let offset = 0;
    for (const chunk of chunks) {
        merged.set(chunk, offset);
        offset += chunk.length;
    }
    return merged;
};

const resampleAudio = (input: Float32Array, sourceRate: number, targetRate: number): Float32Array => {
    if (sourceRate === targetRate) return input;
    const ratio = sourceRate / targetRate;
    const outputLength = Math.max(1, Math.round(input.length / ratio));
    const output = new Float32Array(outputLength);
    for (let index = 0; index < outputLength; index += 1) {
        const position = index * ratio;
        const lower = Math.floor(position);
        const upper = Math.min(lower + 1, input.length - 1);
        const weight = position - lower;
        output[index] = input[lower] * (1 - weight) + input[upper] * weight;
    }
    return output;
};

const encodeWav = (samples: Float32Array, sampleRate: number): Uint8Array => {
    const bytesPerSample = 2;
    const blockAlign = bytesPerSample;
    const buffer = new ArrayBuffer(44 + samples.length * bytesPerSample);
    const view = new DataView(buffer);
    const writeString = (offset: number, value: string) => {
        for (let index = 0; index < value.length; index += 1) {
            view.setUint8(offset + index, value.charCodeAt(index));
        }
    };

    writeString(0, 'RIFF');
    view.setUint32(4, 36 + samples.length * bytesPerSample, true);
    writeString(8, 'WAVE');
    writeString(12, 'fmt ');
    view.setUint32(16, 16, true);
    view.setUint16(20, 1, true);
    view.setUint16(22, 1, true);
    view.setUint32(24, sampleRate, true);
    view.setUint32(28, sampleRate * blockAlign, true);
    view.setUint16(32, blockAlign, true);
    view.setUint16(34, 16, true);
    writeString(36, 'data');
    view.setUint32(40, samples.length * bytesPerSample, true);

    let offset = 44;
    for (const sample of samples) {
        const clamped = Math.max(-1, Math.min(1, sample));
        view.setInt16(offset, clamped < 0 ? clamped * 0x8000 : clamped * 0x7fff, true);
        offset += bytesPerSample;
    }

    return new Uint8Array(buffer);
};

const bytesToBase64 = (bytes: Uint8Array): string => {
    let binary = '';
    const chunkSize = 0x8000;
    for (let offset = 0; offset < bytes.length; offset += chunkSize) {
        binary += String.fromCharCode(...bytes.subarray(offset, offset + chunkSize));
    }
    return window.btoa(binary);
};

const normalizeSpeechLanguage = (language: string | undefined): string | undefined => {
    if (!language) return undefined;
    const normalized = language.split(/[-_]/)[0]?.trim().toLowerCase();
    return normalized || undefined;
};

/** Hook: cycle through thinking messages while loading: typewriter effect */
function useThinkingMessage(isActive: boolean, t: (key: string) => string, intervalMs = 3000): { text: string; isTyping: boolean } {
    const [index, setIndex] = useState(0);
    const [displayText, setDisplayText] = useState('');
    const [isTyping, setIsTyping] = useState(false);
    const prevFullRef = useRef('');

    const thinkingMessages = [
        t('ai.thinking.thinking'),
        t('ai.thinking.analyzing'),
        t('ai.thinking.processing'),
        t('ai.thinking.reasoning'),
        t('ai.thinking.connectingDots'),
        t('ai.thinking.almostThere'),
        t('ai.thinking.craftingResponse'),
        t('ai.thinking.exploringOptions'),
        t('ai.thinking.percolating'),
        t('ai.thinking.synthesizing'),
        t('ai.thinking.evaluating'),
        t('ai.thinking.formulating'),
        t('ai.thinking.brainstorming'),
        t('ai.thinking.crunchingData'),
        t('ai.thinking.pondering'),
        t('ai.thinking.cookingUpIdeas'),
    ];

    // Cycle through messages
    useEffect(() => {
        if (!isActive) { setIndex(0); return; }
        const id = setInterval(() => setIndex(i => (i + 1) % thinkingMessages.length), intervalMs);
        return () => clearInterval(id);
    }, [isActive, intervalMs, thinkingMessages.length]);

    // Typewriter effect for current message
    const fullText = thinkingMessages[index];
    useEffect(() => {
        if (!isActive) { setDisplayText(fullText); setIsTyping(false); return; }
        if (fullText === prevFullRef.current) return;
        prevFullRef.current = fullText;
        setDisplayText('');
        setIsTyping(true);
        let charIdx = 0;
        const timer = setInterval(() => {
            if (charIdx < fullText.length) {
                setDisplayText(fullText.slice(0, charIdx + 1));
                charIdx += 1;
            } else {
                setIsTyping(false);
                clearInterval(timer);
            }
        }, 30);
        return () => clearInterval(timer);
    }, [fullText, isActive]);

    return { text: displayText || fullText, isTyping };
}

// Get provider icon based on type
const getProviderIcon = (type: AIProviderType, size = 12): React.ReactNode => {
    switch (type) {
        case 'google': return <GeminiIcon size={size} />;
        case 'openai': return <OpenAIIcon size={size} />;
        case 'bedrock': return <BedrockIcon size={size} />;
        case 'anthropic': return <AnthropicIcon size={size} />;
        case 'xai': return <XAIIcon size={size} />;
        case 'openrouter': return <OpenRouterIcon size={size} />;
        case 'ollama': return <OllamaIcon size={size} />;
        case 'kimi': return <KimiIcon size={size} />;
        case 'qwen': return <AlibabaModelStudioIcon size={size} />;
        case 'deepseek': return <DeepSeekIcon size={size} />;
        case 'mistral': return <MistralIcon size={size} />;
        case 'groq': return <GroqIcon size={size} />;
        case 'perplexity': return <PerplexityIcon size={size} />;
        case 'cohere': return <CohereIcon size={size} />;
        case 'together': return <TogetherIcon size={size} />;
        case 'ai21': return <AI21Icon size={size} />;
        case 'cerebras': return <CerebrasIcon size={size} />;
        case 'sambanova': return <SambaNovaIcon size={size} />;
        case 'fireworks': return <FireworksIcon size={size} />;
        case 'nvidia': return <NvidiaIcon size={size} />;
        case 'zai': return <ZaiIcon size={size} />;
        case 'hyperbolic': return <HyperbolicIcon size={size} />;
        case 'novita': return <NovitaIcon size={size} />;
        case 'yi': return <YiIcon size={size} />;
        case 'kilo': return <KiloIcon size={size} />;
        case 'neon': return <NeonIcon size={size} />;
        case 'custom': return <Bot size={size} className="text-gray-400" />;
        default: return <Bot size={size} />;
    }
};

const isTransferPlan = (value: unknown): value is TransferPlan => {
    if (!value || typeof value !== 'object') return false;
    const candidate = value as Record<string, unknown>;
    return (candidate.direction === 'upload' || candidate.direction === 'download')
        && typeof candidate.destination === 'string'
        && Array.isArray(candidate.operations);
};

const isTransferPlanResultData = (value: unknown): value is TransferPlanResultData => {
    if (!value || typeof value !== 'object') return false;
    const candidate = value as Record<string, unknown>;
    return candidate.kind === 'transfer_plan' && isTransferPlan(candidate.plan);
};

const buildCodingPatchResultData = (
    toolName: string,
    result: unknown,
    args: Record<string, unknown>,
): CodingPatchResultData | undefined => {
    if (toolName !== 'coding_apply_patch') return undefined;

    const patchResult = normalizeCodingPatchResult(result);
    if (!patchResult) return undefined;

    return {
        kind: 'coding_patch',
        result: patchResult,
        workspaceRoot: typeof args.workspace_root === 'string' ? args.workspace_root : undefined,
        patch: typeof args.patch === 'string' ? args.patch : undefined,
    };
};

const buildCodingCheckpointRestoreResultData = (
    toolName: string,
    result: unknown,
    args: Record<string, unknown>,
): CodingCheckpointRestoreResultData | undefined => {
    if (toolName !== 'coding_checkpoint_restore') return undefined;

    const restoreResult = normalizeCodingCheckpointRestoreResult(result);
    if (!restoreResult) return undefined;

    return {
        kind: 'coding_checkpoint_restore',
        result: restoreResult,
        requestedPaths: Array.isArray(args.paths)
            ? args.paths.filter((path): path is string => typeof path === 'string')
            : undefined,
    };
};

const buildCodingGitResultData = (
    toolName: string,
    result: unknown,
    args: Record<string, unknown>,
): CodingGitResultData | undefined => {
    if (!isCodingGitToolName(toolName)) return undefined;

    const gitResult = normalizeCodingGitResult(toolName, result);
    if (!gitResult) return undefined;

    return {
        kind: 'coding_git',
        toolName,
        result: gitResult,
        requestedPaths: Array.isArray(args.paths)
            ? args.paths.filter((path): path is string => typeof path === 'string')
            : undefined,
        commitMessage: typeof args.message === 'string' ? args.message : undefined,
    };
};

const buildCodingRunCheckResultData = (
    toolName: string,
    result: unknown,
): CodingRunCheckResultData | undefined => {
    if (toolName !== 'coding_run_checks') return undefined;
    const checkResult = normalizeCodingRunCheckResult(result);
    if (!checkResult) return undefined;
    return { kind: 'coding_run_checks', result: checkResult };
};

const buildCodingGitHistoryResultData = (
    toolName: string,
    result: unknown,
): CodingGitHistoryResultData | undefined => {
    if (!isCodingGitHistoryToolName(toolName)) return undefined;
    const historyResult = normalizeCodingGitHistoryResult(toolName, result);
    if (!historyResult) return undefined;
    return { kind: 'coding_git_history', toolName, result: historyResult };
};

const buildCodingVerifyResultData = (
    toolName: string,
    result: unknown,
): CodingVerifyResultData | undefined => {
    if (toolName !== 'coding_verify') return undefined;
    const verifyResult = normalizeCodingVerifyResult(result);
    if (!verifyResult) return undefined;
    return { kind: 'coding_verify', result: verifyResult };
};

const buildCodingDiagnosticsResultData = (
    toolName: string,
    result: unknown,
): CodingDiagnosticsResultData | undefined => {
    if (toolName !== 'coding_diagnostics') return undefined;
    const diagnosticsResult = normalizeCodingDiagnosticsResult(result);
    if (!diagnosticsResult) return undefined;
    return { kind: 'coding_diagnostics', result: diagnosticsResult };
};

const buildCodingSearchResultData = (
    toolName: string,
    result: unknown,
): CodingSearchResultData | undefined => {
    if (toolName !== 'coding_search') return undefined;
    const searchResult = normalizeCodingSearchResult(result);
    if (!searchResult) return undefined;
    return { kind: 'coding_search', result: searchResult };
};

const getMutationTargetForTool = (
    toolName: string,
    args: Record<string, unknown>,
): 'remote' | 'local' | 'both' | undefined => {
    if (
        (toolName === 'coding_apply_patch' || toolName === 'coding_checkpoint_restore')
        && args.dry_run === true
    ) {
        return undefined;
    }

    return MUTATION_TOOLS[toolName];
};

const TransferPlanReview: React.FC<{
    plan: TransferPlan;
    isExecuting: boolean;
    onExecute: (selectedOperationIds: string[]) => Promise<void>;
}> = ({ plan, isExecuting, onExecute }) => {
    const t = useTranslation();
    const defaultSelection = useMemo(
        () => new Set(plan.operations.filter(op => op.category !== 'prepare').map(op => op.id)),
        [plan],
    );
    const [selectedOperationIds, setSelectedOperationIds] = useState<Set<string>>(defaultSelection);

    useEffect(() => {
        setSelectedOperationIds(defaultSelection);
    }, [defaultSelection]);

    const toggleOperation = (operationId: string) => {
        setSelectedOperationIds(prev => {
            const next = new Set(prev);
            if (next.has(operationId)) next.delete(operationId);
            else next.add(operationId);
            return next;
        });
    };

    const selectedCount = selectedOperationIds.size;

    return (
        <div className="mt-3 rounded-lg border border-cyan-500/30 bg-cyan-500/5 p-3">
            <div className="flex items-start justify-between gap-3">
                <div>
                    <div className="flex items-center gap-2 text-sm font-semibold text-cyan-300">
                        {plan.direction === 'upload' ? <Upload size={14} /> : <Download size={14} />}
                        <span>{t('ai.transferPlan.title')}</span>
                    </div>
                    <p className="mt-1 text-xs text-cyan-100/80">
                        {plan.summary}
                    </p>
                    <p className="mt-1 text-[11px] text-cyan-100/60">
                        {t('ai.transferPlan.destination', { destination: plan.destination })}
                    </p>
                </div>
                <button
                    onClick={() => void onExecute(Array.from(selectedOperationIds))}
                    disabled={isExecuting || selectedCount === 0}
                    className="rounded-lg bg-cyan-500 px-3 py-1.5 text-xs font-semibold text-slate-950 transition hover:bg-cyan-400 disabled:cursor-not-allowed disabled:opacity-50"
                >
                    {isExecuting ? t('ai.toolApproval.executing') : t('ai.executeOperations', { count: selectedCount })}
                </button>
            </div>

            {plan.warnings.length > 0 && (
                <div className="mt-3 rounded-lg border border-amber-500/30 bg-amber-500/10 p-2 text-xs text-amber-100">
                    <div className="mb-1 flex items-center gap-1 font-medium text-amber-300">
                        <AlertTriangle size={12} />
                        <span>{t('ai.transferPlan.warnings')}</span>
                    </div>
                    <ul className="space-y-1">
                        {plan.warnings.map((warning, index) => (
                            <li key={`${warning}-${index}`}>{warning}</li>
                        ))}
                    </ul>
                </div>
            )}

            <div className="mt-3 space-y-2">
                {plan.operations.map((operation: TransferPlanOperation) => {
                    const isPrepare = operation.category === 'prepare';
                    const isSelected = isPrepare || selectedOperationIds.has(operation.id);
                    return (
                        <div
                            key={operation.id}
                            className={`flex items-start gap-3 rounded-lg border p-2 text-xs ${isSelected ? 'border-cyan-400/40 bg-cyan-400/10' : 'border-white/10 bg-white/5'}`}
                        >
                            <Checkbox
                                checked={isSelected}
                                disabled={isPrepare || isExecuting}
                                onChange={() => toggleOperation(operation.id)}
                            />
                            <div className="min-w-0 flex-1">
                                <div className="flex items-center gap-2">
                                    <span className="font-medium text-white">{operation.title}</span>
                                    <span className="rounded-full border border-white/10 px-2 py-0.5 text-[10px] uppercase tracking-wide text-white/60">
                                        {operation.category}
                                    </span>
                                </div>
                                <p className="mt-1 text-white/70">{operation.description}</p>
                                {Array.isArray(operation.dependsOn) && operation.dependsOn.length > 0 && (
                                    <p className="mt-1 text-[10px] text-white/45">
                                        {t(operation.dependsOn.length === 1 ? 'ai.transferPlan.dependsOnOne' : 'ai.transferPlan.dependsOnMany', { count: operation.dependsOn.length })}
                                    </p>
                                )}
                            </div>
                        </div>
                    );
                })}
            </div>
        </div>
    );
};

export const AIChat: React.FC<AIChatProps> = ({ className = '', remotePath, localPath, appTheme = 'dark', providerType, isConnected, connectionOwner, selectedFiles, serverHost, serverPort, serverUser, activeFilePanel, isCloudConnection, onFileMutation, editorFileName, editorFilePath, editorFileIsRemote, editorFileOwner, aiSettingsOpenRequest, appLocked = false }) => {
    const t = useTranslation();

    // Conversation management (hook)
    const {
        messages, setMessages, conversations, activeConversationId,
        showHistory, setShowHistory, showExportMenu, setShowExportMenu,
        expandedMessages, setExpandedMessages,
        messagesRef,
        persistConversation, startNewChat: startNewChatBase, switchConversation: switchConversationBase,
        handleDeleteConversation, loadChatHistory, exportConversation, conversationUsageKey,
        activeBranchId, forkConversation, switchBranch, deleteBranch, historyUnsaved,
    } = useAIChatConversations();

    // Image/vision handling (hook)
    const { attachedImages, handleImagePick, handlePaste, removeImage, clearImages } = useAIChatImages();

    // Theme-aware classes (light/dark/tokyo/cyber)
    const ct = useMemo(() => {
        switch (appTheme) {
            // 'ice' is a light (frost) theme with no `.dark` class: use the light
            // palette so the AeroAgent chat is not dark under Ice (was falling
            // through to the dark default).
            case 'ice':
            case 'light': return {
                bg: 'bg-white', bgSecondary: 'bg-gray-100', bgSecondaryHalf: 'bg-gray-100/50',
                bgSecondaryHover: 'hover:bg-gray-200', bgHalf: 'bg-gray-50/80',
                border: 'border-gray-300', borderSolid: 'border-gray-300',
                text: 'text-gray-900', textSecondary: 'text-gray-600', textMuted: 'text-gray-500',
                textHover: 'hover:text-gray-900',
                btn: 'text-gray-500 hover:text-gray-900 hover:bg-gray-200',
                userMsg: 'bg-blue-100 text-blue-900 border border-blue-300',
                userMsgMeta: 'text-blue-600/60',
                assistantMsg: 'bg-gray-100 text-gray-900',
                prose: 'prose prose-sm',
                gradient: 'from-gray-100',
                inputBg: 'bg-gray-100 border-gray-300', inputText: 'text-gray-900 placeholder-gray-400',
                dropdown: 'bg-white border-gray-300 shadow-lg',
                dropdownItem: 'hover:bg-gray-100', dropdownText: 'text-gray-900',
                sidebarBg: 'border-gray-300 bg-gray-50',
                sidebarActive: 'bg-purple-100 text-purple-700',
                sidebarInactive: 'text-gray-600 hover:bg-gray-200 hover:text-gray-900',
                modelSelected: 'bg-gray-200',
            };
            case 'tokyo': return {
                bg: 'bg-[#1a1b26]', bgSecondary: 'bg-[#16161e]', bgSecondaryHalf: 'bg-[#16161e]/50',
                bgSecondaryHover: 'hover:bg-[#292e42]', bgHalf: 'bg-[#1a1b26]/80',
                border: 'border-[#292e42]', borderSolid: 'border-[#414868]',
                text: 'text-[#c0caf5]', textSecondary: 'text-[#a9b1d6]', textMuted: 'text-[#565f89]',
                textHover: 'hover:text-[#c0caf5]',
                btn: 'text-[#565f89] hover:text-[#c0caf5] hover:bg-[#292e42]',
                userMsg: 'bg-[#24283b] text-[#7aa2f7] border border-[#7aa2f7]/30',
                userMsgMeta: 'text-[#7aa2f7]/50',
                assistantMsg: 'bg-[#16161e]/80 text-[#c0caf5]',
                prose: 'prose prose-invert prose-sm',
                gradient: 'from-[#16161e]',
                inputBg: 'bg-[#16161e] border-[#292e42]', inputText: 'text-[#c0caf5] placeholder-[#565f89]',
                dropdown: 'bg-[#16161e] border-[#292e42] shadow-xl',
                dropdownItem: 'hover:bg-[#292e42]', dropdownText: 'text-[#c0caf5]',
                sidebarBg: 'border-[#292e42] bg-[#16161e]/30',
                sidebarActive: 'bg-[#9d7cd8]/20 text-[#bb9af7]',
                sidebarInactive: 'text-[#565f89] hover:bg-[#292e42]/50 hover:text-[#a9b1d6]',
                modelSelected: 'bg-[#292e42]',
            };
            case 'cyber': return {
                bg: 'bg-[#0a0e17]', bgSecondary: 'bg-[#0d1117]', bgSecondaryHalf: 'bg-[#0d1117]/50',
                bgSecondaryHover: 'hover:bg-emerald-500/10', bgHalf: 'bg-[#0a0e17]/80',
                border: 'border-emerald-900/40', borderSolid: 'border-emerald-800/50',
                text: 'text-emerald-100', textSecondary: 'text-emerald-400/70', textMuted: 'text-emerald-600/60',
                textHover: 'hover:text-emerald-200',
                btn: 'text-gray-500 hover:text-emerald-300 hover:bg-emerald-500/10',
                userMsg: 'bg-cyan-950/40 text-cyan-100 border border-cyan-500/30',
                userMsgMeta: 'text-cyan-400/50',
                assistantMsg: 'bg-[#0d1117]/80 text-emerald-100',
                prose: 'prose prose-invert prose-sm',
                gradient: 'from-[#0d1117]',
                inputBg: 'bg-[#0d1117] border-emerald-800/50', inputText: 'text-emerald-100 placeholder-emerald-700',
                dropdown: 'bg-[#0d1117] border-emerald-800/50 shadow-xl shadow-emerald-900/20',
                dropdownItem: 'hover:bg-emerald-500/10', dropdownText: 'text-emerald-100',
                sidebarBg: 'border-emerald-900/40 bg-[#0d1117]/30',
                sidebarActive: 'bg-emerald-500/20 text-emerald-300',
                sidebarInactive: 'text-gray-500 hover:bg-emerald-500/10 hover:text-emerald-300',
                modelSelected: 'bg-emerald-900/30',
            };
            case 'truedark': return {
                bg: 'bg-[#0d1117]', bgSecondary: 'bg-[#010409]', bgSecondaryHalf: 'bg-[#010409]/60',
                bgSecondaryHover: 'hover:bg-[#161b22]', bgHalf: 'bg-[#0d1117]/80',
                border: 'border-[#30363d]', borderSolid: 'border-[#30363d]',
                text: 'text-[#e6edf3]', textSecondary: 'text-[#8b949e]', textMuted: 'text-[#6e7681]',
                textHover: 'hover:text-[#f0f6fc]',
                btn: 'text-[#8b949e] hover:text-[#e6edf3] hover:bg-[#161b22]',
                userMsg: 'bg-[#161b22] text-[#e6edf3] border border-[#30363d]',
                userMsgMeta: 'text-[#8b949e]',
                assistantMsg: 'bg-[#161b22]/80 text-[#e6edf3]',
                prose: 'prose prose-invert prose-sm',
                gradient: 'from-[#010409]',
                inputBg: 'bg-[#0d1117] border-[#30363d]', inputText: 'text-[#e6edf3] placeholder-[#6e7681]',
                dropdown: 'bg-[#0d1117] border-[#30363d] shadow-xl',
                dropdownItem: 'hover:bg-[#161b22]', dropdownText: 'text-[#e6edf3]',
                sidebarBg: 'border-[#30363d] bg-[#010409]/30',
                sidebarActive: 'bg-[#1f6feb]/20 text-[#79c0ff]',
                sidebarInactive: 'text-[#8b949e] hover:bg-[#161b22] hover:text-[#e6edf3]',
                modelSelected: 'bg-[#161b22]',
            };
            case 'green': return {
                bg: 'bg-[#0f1f17]', bgSecondary: 'bg-[#081410]', bgSecondaryHalf: 'bg-[#081410]/60',
                bgSecondaryHover: 'hover:bg-green-500/10', bgHalf: 'bg-[#0f1f17]/80',
                border: 'border-green-900/40', borderSolid: 'border-green-800/50',
                text: 'text-[#e8f5ec]', textSecondary: 'text-[#a7c4b1]', textMuted: 'text-[#6b8a78]',
                textHover: 'hover:text-[#f0fdf4]',
                btn: 'text-[#6b8a78] hover:text-[#e8f5ec] hover:bg-green-500/10',
                userMsg: 'bg-green-950/40 text-[#e8f5ec] border border-green-500/30',
                userMsgMeta: 'text-green-400/60',
                assistantMsg: 'bg-[#081410]/80 text-[#e8f5ec]',
                prose: 'prose prose-invert prose-sm',
                gradient: 'from-[#081410]',
                inputBg: 'bg-[#081410] border-green-800/50', inputText: 'text-[#e8f5ec] placeholder-[#6b8a78]',
                dropdown: 'bg-[#081410] border-green-800/50 shadow-xl shadow-green-900/20',
                dropdownItem: 'hover:bg-green-500/10', dropdownText: 'text-[#e8f5ec]',
                sidebarBg: 'border-green-900/40 bg-[#081410]/30',
                sidebarActive: 'bg-green-500/20 text-green-300',
                sidebarInactive: 'text-[#6b8a78] hover:bg-green-500/10 hover:text-[#e8f5ec]',
                modelSelected: 'bg-green-900/30',
            };
            case 'redhorse': return {
                bg: 'bg-[#111111]', bgSecondary: 'bg-[#0a0a0a]', bgSecondaryHalf: 'bg-[#0a0a0a]/60',
                bgSecondaryHover: 'hover:bg-red-500/10', bgHalf: 'bg-[#111111]/80',
                border: 'border-white/10', borderSolid: 'border-white/15',
                text: 'text-white', textSecondary: 'text-[#f1d6d8]', textMuted: 'text-[#b08488]',
                textHover: 'hover:text-white',
                btn: 'text-[#b08488] hover:text-white hover:bg-red-500/10',
                userMsg: 'bg-red-950/40 text-[#f1d6d8] border border-red-500/30',
                userMsgMeta: 'text-red-400/60',
                assistantMsg: 'bg-[#0a0a0a]/80 text-white',
                prose: 'prose prose-invert prose-sm',
                gradient: 'from-[#0a0a0a]',
                inputBg: 'bg-[#0a0a0a] border-white/15', inputText: 'text-white placeholder-[#b08488]',
                dropdown: 'bg-[#0a0a0a] border-white/15 shadow-xl shadow-black/40',
                dropdownItem: 'hover:bg-red-500/10', dropdownText: 'text-white',
                sidebarBg: 'border-white/10 bg-[#0a0a0a]/30',
                sidebarActive: 'bg-red-500/20 text-red-300',
                sidebarInactive: 'text-[#b08488] hover:bg-red-500/10 hover:text-[#f1d6d8]',
                modelSelected: 'bg-red-900/30',
            };
            default: return { // dark
                bg: 'bg-gray-900', bgSecondary: 'bg-gray-800', bgSecondaryHalf: 'bg-gray-800/50',
                bgSecondaryHover: 'hover:bg-gray-700', bgHalf: 'bg-gray-800/80',
                border: 'border-gray-700/50', borderSolid: 'border-gray-600',
                text: 'text-gray-200', textSecondary: 'text-gray-400', textMuted: 'text-gray-500',
                textHover: 'hover:text-white',
                btn: 'text-gray-400 hover:text-white hover:bg-gray-700',
                userMsg: 'bg-[#1e2a3a] text-blue-100 border border-blue-900/40',
                userMsgMeta: 'text-blue-300/60',
                assistantMsg: 'bg-gray-800/80 text-gray-200',
                prose: 'prose prose-invert prose-sm',
                gradient: 'from-gray-800',
                inputBg: 'bg-gray-800 border-gray-600', inputText: 'text-white placeholder-gray-500',
                dropdown: 'bg-gray-800 border-gray-600 shadow-xl',
                dropdownItem: 'hover:bg-gray-700', dropdownText: 'text-gray-200',
                sidebarBg: 'border-gray-700/50 bg-gray-800/30',
                sidebarActive: 'bg-purple-600/20 text-purple-300',
                sidebarInactive: 'text-gray-400 hover:bg-gray-700/50 hover:text-gray-200',
                modelSelected: 'bg-gray-700/50',
            };
        }
    }, [appTheme]);

    const [input, setInput] = useState('');
    const mentionCandidates = useMemo(() => extractContextMentionCandidates(input), [input]);
    const [showModelSelector, setShowModelSelector] = useState(false);
    const [showContextMenu, setShowContextMenu] = useState(false);
    const [showSettings, setShowSettings] = useState(false);
    // GUI controller request channel: the typed settings_open/settings_close
    // intents drive the same AI Settings modal the header button opens. A
    // human close is honored (the request resets via the panel's open report
    // in App), so the effect only reacts to actual request transitions.
    useEffect(() => {
        if (typeof aiSettingsOpenRequest === 'boolean') setShowSettings(aiSettingsOpenRequest);
    }, [aiSettingsOpenRequest]);
    const [isLoading, setIsLoading] = useState(false);
    const [delegateLocal, setDelegateLocal] = useState(false);
    const [delegationView, setDelegationView] = useState<DelegationView | null>(null);
    const [remoteWorkerProfiles, setRemoteWorkerProfiles] = useState<DelegatedRemoteProfile[]>([]);
    const [selectedRemoteWorkerIds, setSelectedRemoteWorkerIds] = useState<string[]>([]);
    const { text: thinkingMessage, isTyping: thinkingIsTyping } = useThinkingMessage(isLoading, t);
    const [isListening, setIsListening] = useState(false);
    const [isTranscribingAudio, setIsTranscribingAudio] = useState(false);
    const [voiceStatus, setVoiceStatus] = useState<string | null>(null);
    const [copiedId, setCopiedId] = useState<string | null>(null);
    const [availableModels, setAvailableModels] = useState<SelectedModel[]>([]);
    const [selectedModel, setSelectedModel] = useState<SelectedModel | null>(null);
    const [pendingToolCalls, setPendingToolCalls] = useState<AgentToolCall[]>([]);
    const [executingTransferPlanId, setExecutingTransferPlanId] = useState<string | null>(null);
    const [isAutoExecuting, setIsAutoExecuting] = useState(false);
    const [autoStepCount, setAutoStepCount] = useState(0);
    const [macros] = useState<ToolMacro[]>(DEFAULT_MACROS);

    // Phase 4: Search, Templates, token count
    const [showSearch, setShowSearch] = useState(false);
    const [showHistoryManager, setShowHistoryManager] = useState(false);
    const [showTemplates, setShowTemplates] = useState(false);
    const [conversationTokens, setConversationTokens] = useState<number | null>(null);
    const messageListRef = useRef<HTMLDivElement>(null);
    // PERF-07: only materialize the search-projection array while the Ctrl+F
    // overlay is open. Otherwise every streamed token would rebuild an O(N)
    // array for a hidden component.
    const searchMessages = useMemo(() =>
        showSearch ? messages.map(m => ({ id: m.id, role: m.role, content: m.content })) : [],
        [messages, showSearch]
    );

    // The tools under way: one that has started goes on after its turn ends, and
    // the chat says so. By a ref, so that a new language ends no turn.
    const tRef = useRef(t);
    useLayoutEffect(() => { tRef.current = t; }, [t]);
    const toolRunsRef = useRef<ReturnType<typeof createToolRuns> | null>(null);
    toolRunsRef.current ??= createToolRuns((id, outcome) => {
        keepLateOutcome(id, outcome);
        setMessages(prev => withLateOutcome(prev, id, outcome, tRef.current));
    });
    // A chat or a branch put on screen: a tool it names can have ended meanwhile.
    useEffect(() => {
        setMessages(prev => withKeptOutcomes(prev, tRef.current));
    }, [activeConversationId, activeBranchId, setMessages]);

    // Cancel the active backend stream and clean up frontend state
    const cancelActiveStream = useCallback(() => {
        if (activeDelegationIdRef.current) {
            const requestId = activeDelegationIdRef.current;
            activeDelegationIdRef.current = null;
            cancelRequestedDelegationIdRef.current = null;
            invoke('ai_cancel_delegation', { requestId }).catch(() => {});
            setDelegationView(previous => previous?.requestId === requestId
                ? null : previous);
        }
        if (activeStreamIdRef.current) {
            invoke('ai_cancel_stream', { streamId: activeStreamIdRef.current }).catch(() => {});
            activeStreamIdRef.current = null;
        }
        chatRequestsRef.current.cancel();
        turnTargetsRef.current.end();
        if (streamUnlistenRef.current) {
            streamUnlistenRef.current();
            streamUnlistenRef.current = null;
        }
        const stopped = toolRunsRef.current!.leave(activeTurnRef.current);
        if (stopped.length > 0) {
            const notice = stoppedToolsMessage(stopped, tRef.current);
            // At once too: a chat that leaves the screen now is saved from here.
            messagesRef.current = [...messagesRef.current, notice];
            setMessages(prev => [...prev, notice]);
        }
        autoStopRef.current = true;
        setIsAutoExecuting(false);
        setIsLoading(false);
        activeTurnRef.current = null;
        toolExposureRef.current = null;
        multiStepContextRef.current = null;
        streamingMsgIdRef.current = null;
    }, [messagesRef, setMessages]);

    // Stop is a request until the backend has joined all workers. Keep the
    // active identity and event subscription until that terminal response.
    const requestStopGeneration = useCallback(() => {
        const requestId = activeDelegationIdRef.current;
        if (!requestId) {
            cancelActiveStream();
            // The calls still on screen are of the turn that ends here.
            setPendingToolCalls([]);
            return;
        }
        if (cancelRequestedDelegationIdRef.current === requestId) return;
        cancelRequestedDelegationIdRef.current = requestId;
        setDelegationView(previous => previous?.requestId === requestId
            ? { ...previous, status: 'cancelling' } : previous);
        invoke('ai_cancel_delegation', { requestId }).catch(() => {
            if (cancelRequestedDelegationIdRef.current !== requestId) return;
            cancelRequestedDelegationIdRef.current = null;
            setDelegationView(previous => previous?.requestId === requestId
                ? { ...previous, status: 'running' } : previous);
        });
    }, [cancelActiveStream]);

    // Wrap startNewChat to also clear pending tool calls, token budget, and token count
    const startNewChat = useCallback(() => {
        cancelActiveStream();
        setDelegationView(null);
        startNewChatBase();
        setPendingToolCalls([]);
        setTokenBudgetData(null);
        setConversationTokens(null);
    }, [startNewChatBase, cancelActiveStream]);

    // Unmount cleanup: abort any stream in flight. Previously closing DevTools
    // mid-stream left the Tauri listener registered and the backend SSE task
    // writing into a dead tree: tokens continued to be billed and the
    // `ai-stream-*` channel stayed subscribed until the next reload.
    useEffect(() => () => {
        cancelActiveStream();
    }, [cancelActiveStream]);

    // BUG-008: Wrap switchConversation: await async base, clear pending tools first
    // A6-06: Abort any ongoing streaming before switching conversation
    const switchConversation = useCallback(async (conv: Conversation) => {
        cancelActiveStream();
        setDelegationView(null);
        setIsLoading(false);
        setPendingToolCalls([]);
        await switchConversationBase(conv);
    }, [switchConversationBase, cancelActiveStream]);
    // AI settings cached from vault (sync init from localStorage, then async vault refresh)
    const [cachedAiSettings, setCachedAiSettings] = useState<AISettings | null>(() => {
        try {
            const raw = localStorage.getItem('aeroftp_ai_settings');
            return raw ? JSON.parse(raw) : null;
        } catch { return null; }
    });
    // Extreme mode: auto-approve all tools, increased step limit (Cyber + True Dark themes only)
    // Unified Agent Mode: safe → normal → expert → extreme
    const [agentMode, setAgentMode] = useState<AgentMode>(() => {
        try {
            const saved = localStorage.getItem('aeroftp_ai_agent_mode');
            if (saved && ['safe', 'normal', 'expert', 'extreme'].includes(saved)) {
                return saved as AgentMode;
            }
            // Migrate from old system
            const oldExtreme = localStorage.getItem('aeroftp_ai_extreme_mode');
            const docEl = document.documentElement;
            if (oldExtreme === 'true' && (docEl.classList.contains('cyber') || docEl.classList.contains('truedark'))) {
                localStorage.setItem('aeroftp_ai_agent_mode', 'extreme');
                localStorage.removeItem('aeroftp_ai_extreme_mode');
                localStorage.removeItem('aeroftp_ai_approval_profile');
                return 'extreme';
            }
            const oldProfile = localStorage.getItem('aeroftp_ai_approval_profile');
            if (oldProfile) {
                const migrated: AgentMode = oldProfile === 'strict' ? 'safe' : oldProfile === 'fast' ? 'expert' : 'normal';
                localStorage.setItem('aeroftp_ai_agent_mode', migrated);
                localStorage.removeItem('aeroftp_ai_extreme_mode');
                localStorage.removeItem('aeroftp_ai_approval_profile');
                return migrated;
            }
            return 'normal';
        } catch { return 'normal'; }
    });
    const agentModeRef = useRef<AgentMode>(agentMode);
    useEffect(() => { agentModeRef.current = agentMode; }, [agentMode]);
    // Reset extreme mode when leaving Cyber or True Dark theme
    useEffect(() => {
        if (appTheme !== 'cyber' && appTheme !== 'truedark' && agentMode === 'extreme') {
            setAgentMode('normal');
            localStorage.setItem('aeroftp_ai_agent_mode', 'normal');
        }
    }, [appTheme]);
    const [showExtremeWarning, setShowExtremeWarning] = useState(false);
    const [isDragOver, setIsDragOver] = useState(false);

    // Listen for agent mode changes from AISettingsPanel
    useEffect(() => {
        const handleModeChange = (e: Event) => {
            const mode = (e as CustomEvent).detail as string;
            if (['safe', 'normal', 'expert', 'extreme'].includes(mode)) {
                setAgentMode(mode as AgentMode);
            }
        };
        window.addEventListener('agent-mode-changed', handleModeChange);
        return () => window.removeEventListener('agent-mode-changed', handleModeChange);
    }, []);

    const autoStopRef = useRef(false);
    const activeTurnRef = useRef<string | null>(null);
    const toolExposureRef = useRef<ToolExposure | null>(null);
    // Track executed tool signatures to detect duplicate consecutive calls across multi-step restarts
    const executedToolSignaturesRef = useRef(new Set<string>());
    // The tokens of the turn on screen: its reply shows the whole of it, since a
    // step that ends in a tool call has no message of its own.
    const turnTokensRef = useRef<{ scope: unknown; info: Message['tokenInfo'] }>({ scope: undefined, info: undefined });
    const multiStepContextRef = useRef<{
        aiRequest: Record<string, unknown>;
        messageHistory: Array<Record<string, unknown>>;
        modelInfo: { modelName: string; providerName: string; providerType: AIProviderType };
        modelDef: { supportsStreaming?: boolean; supportsTools?: boolean; supportsThinking?: boolean; supportsParallelTools?: boolean; maxContextTokens?: number; maxContextTokensChosen?: boolean } | undefined;
    } | null>(null);
    const streamingMsgIdRef = useRef<string | null>(null);
    const activeStreamIdRef = useRef<string | null>(null);
    const activeDelegationIdRef = useRef<string | null>(null);
    const cancelRequestedDelegationIdRef = useRef<string | null>(null);
    // Non-streaming ai_chat calls in flight, cancelled in the backend by Stop.
    const chatRequestsRef = useRef(createChatRequests(invoke));
    const turnTargetsRef = useRef(createTurnTargets(invoke));
    const streamUnlistenRef = useRef<(() => void) | null>(null);
    useTauriListener<{ requestId: string; event: DelegationEvent }>('ai-delegation-event', ({ payload }) => {
        if (!payload?.event || typeof payload.event.sequence !== 'number') return;
        setDelegationView(previous => {
            if (!previous || previous.requestId !== payload.requestId || !['running', 'cancelling'].includes(previous.status)) return previous;
            if (previous.events.some(event => event.sequence === payload.event.sequence)) return previous;
            return {
                ...previous,
                events: [...previous.events, payload.event].sort((a, b) => a.sequence - b.sequence).slice(-16),
            };
        });
    });
    const messagesEndRef = useRef<HTMLDivElement>(null);
    const inputRef = useRef<HTMLTextAreaElement>(null);
    const voiceCaptureRef = useRef<VoiceCaptureRefs>({
        stream: null,
        audioContext: null,
        source: null,
        processor: null,
        sink: null,
        sampleRate: VOICE_SAMPLE_RATE,
    });
    const recordedChunksRef = useRef<Float32Array[]>([]);
    const voiceStatusTimeoutRef = useRef<number | null>(null);
    const ragIndexRef = useRef<Record<string, unknown> | null>(null);
    const ragIndexedPathRef = useRef<string | null>(null);
    const sessionApprovedToolsRef = useRef<Set<string>>(new Set());
    const backendApprovalQueueRef = useRef<Promise<void>>(Promise.resolve());
    const [pluginManifests, setPluginManifests] = useState<PluginManifest[]>([]);
    const [mcpServers, setMcpServers] = useState<McpServerSnapshot[]>([]);

    // Phase 3: Context Intelligence
    const projectPath = localPath || remotePath;
    const { memory: agentMemory, searchMemory, refreshMemory: refreshAgentMemory } = useAgentMemory(projectPath);
    const projectContextRef = useRef<ProjectContext | null>(null);
    const gitSummaryRef = useRef<string | null>(null);
    const gitBranchRef = useRef<string | null>(null);
    const fileImportsRef = useRef<string[]>([]);
    const [tokenBudgetData, setTokenBudgetData] = useState<TokenBudgetData | null>(null);

    // Load plugins on mount
    useEffect(() => {
        invoke<PluginManifest[]>('list_plugins')
            .then(manifests => setPluginManifests(manifests))
            .catch(() => setPluginManifests([]));
    }, []);

    // MCP tools come from live backend snapshots; a failing load offers none.
    useEffect(() => {
        const loader = mcpSnapshotLoader(invoke, setMcpServers);
        const load = () => { void loader.load(); };
        load();
        const onProfilesChanged = (event: Event) => {
            if ((event as CustomEvent<{ accountChanged?: boolean }>).detail?.accountChanged) void loader.reset();
        };
        window.addEventListener(MCP_SERVERS_CHANGED, load);
        window.addEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
        return () => {
            loader.stop();
            window.removeEventListener(MCP_SERVERS_CHANGED, load);
            window.removeEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
        };
    }, []);

    const toolRegistry = useMemo(() => buildToolRegistry(pluginManifests, macros, mcpServers), [pluginManifests, macros, mcpServers]);
    const toolRegistryRef = useRef(toolRegistry);
    useLayoutEffect(() => { toolRegistryRef.current = toolRegistry; }, [toolRegistry]);
    const allTools = toolRegistry.map(entry => entry.tool);

    const isLoadedTool = (name: string) => toolExposureRef.current?.permits(activeTurnRef.current, name, toolRegistryRef.current) === true;

    /** Auto-approval logic based on unified agent mode and session memory. */
    const isAutoApproved = useCallback((toolName: string) => {
        const mode = agentModeRef.current;
        // Extreme: auto-approve ALL tools in the frontend.
        // The backend OS dialog is the single confirmation gate for mutative tools.
        if (mode === 'extreme') return true;
        // Never auto-approve destructive or credential-backed tools in other modes
        const NEVER_AUTO_APPROVE = ['shell_execute', 'local_delete', 'local_trash', 'archive_decompress', 'server_exec', 'coding_checkpoint_restore', 'coding_apply_patch', 'coding_git_stage', 'coding_git_commit'];
        if (NEVER_AUTO_APPROVE.includes(toolName)) return false;
        // Safe tools always auto-approved in all modes
        if (isSafeTool(toolName, allTools)) return true;
        // Safe mode: only safe tools auto-approved, no session memory
        if (mode === 'safe') return false;
        // Expert: medium tools auto-approved, high uses session memory
        if (mode === 'expert') {
            const tool = allTools
                ? allTools.find(t => t.name === toolName)
                : getToolByName(toolName);
            if (tool && tool.dangerLevel === 'medium') return true;
            return sessionApprovedToolsRef.current.has(toolName);
        }
        // Normal (default): session-approved only
        return sessionApprovedToolsRef.current.has(toolName);
    }, [allTools]);

    /** Effective max steps driven by agent mode */
    const effectiveMaxSteps = AGENT_MODE_MAX_STEPS[agentMode];

    const scrollRafRef = useRef<number | null>(null);
    const scrollToBottom = useCallback(() => {
        // PERF-03: coalesce scrolls to one per animation frame. During streaming
        // use instant scroll (re-issuing a smooth scroll every chunk thrashes the
        // animation) and skip the scroll entirely if the user has scrolled up to
        // read earlier output; reserve the smooth settle for the idle state.
        if (scrollRafRef.current !== null) return;
        scrollRafRef.current = requestAnimationFrame(() => {
            scrollRafRef.current = null;
            const streaming = activeStreamIdRef.current !== null;
            if (streaming) {
                const list = messageListRef.current;
                if (list && list.scrollHeight - list.scrollTop - list.clientHeight > 150) {
                    return;
                }
            }
            messagesEndRef.current?.scrollIntoView({ behavior: streaming ? 'auto' : 'smooth' });
        });
    }, []);

    const runSerializedBackendApproval = useCallback(async <T,>(task: () => Promise<T>): Promise<T> => {
        const previous = backendApprovalQueueRef.current;
        let release = () => {};
        backendApprovalQueueRef.current = new Promise<void>((resolve) => {
            release = resolve;
        });

        await previous;
        try {
            return await task();
        } finally {
            release();
        }
    }, []);

    // Phase 4: Keyboard shortcuts (#79)
    const shortcuts = getDefaultShortcuts({
        clearChat: startNewChat,
        newChat: startNewChat,
        exportChat: () => exportConversation('markdown'),
        toggleSearch: () => setShowSearch(prev => !prev),
        focusInput: () => inputRef.current?.focus(),
    });
    useKeyboardShortcuts(shortcuts);

    // Phase 4: Handle search highlight navigation
    const handleSearchHighlightMessage = useCallback((messageId: string) => {
        const msgEl = messageListRef.current?.querySelector(`[data-message-id="${messageId}"]`);
        if (msgEl) msgEl.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }, []);

    // Phase 4: Template selection handler (#75)
    const handleTemplateSelect = useCallback((template: PromptTemplate) => {
        const resolved = resolveTemplate(template, {
            selection: input.startsWith('/') ? '' : input,
            fileName: editorFileName,
            filePath: editorFilePath,
        });
        setInput(resolved);
        setShowTemplates(false);
        setTimeout(() => {
            if (inputRef.current) {
                inputRef.current.focus();
                inputRef.current.style.height = 'auto';
                inputRef.current.style.height = Math.min(inputRef.current.scrollHeight, 120) + 'px';
            }
        }, 50);
    }, [input, editorFileName, editorFilePath]);

    // Tool labels and markdown rendering moved to MarkdownRenderer.tsx

    useEffect(() => {
        scrollToBottom();
    }, [messages, scrollToBottom]);

    // PERF-03: cancel any pending scroll frame on unmount.
    useEffect(() => () => {
        if (scrollRafRef.current !== null) cancelAnimationFrame(scrollRafRef.current);
    }, []);

    // Debounced persist (fix H-004: stale closure + rapid fire)
    // BUG-009: Capture convId at timer creation to prevent cross-contamination on switch
    useEffect(() => {
        if (messages.length === 0) return;
        const currentConvId = activeConversationId;
        const timer = setTimeout(() => {
            // Only persist if still on the same conversation
            if (activeConversationId === currentConvId) {
                persistConversation(messages);
            }
        }, 1500);
        return () => clearTimeout(timer);
    }, [messages, persistConversation, activeConversationId]);

    // Save conversation on unmount (component destroyed when DevTools closes)
    useEffect(() => {
        return () => {
            if (messagesRef.current.length > 0) persistConversation(messagesRef.current);
        };
    // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);

    // Load available models from settings (API keys fetched from OS Keyring)
    const loadModelsGenerationRef = useRef(0);
    const loadModels = useCallback(async () => {
        const current = ++loadModelsGenerationRef.current;
        // Read from vault with localStorage fallback, update cache
        const settings = await secureGetWithFallback<AISettings>('ai_settings', 'aeroftp_ai_settings');
        if (!settings || current !== loadModelsGenerationRef.current) return;
        try {
            settings.providers = reconcileProviderNames(settings.providers);
            const models: SelectedModel[] = [];

            // Check which providers have API keys in keyring
            const enabledProviders: string[] = [];
            for (const p of settings.providers) {
                if (!p.isEnabled) continue;
                // Ollama doesn't need an API key
                if (p.type === 'ollama') {
                    enabledProviders.push(p.id);
                    continue;
                }
                // Check if API key exists (either in-memory from migration or in keyring)
                if (p.apiKey) {
                    enabledProviders.push(p.id);
                } else {
                    try {
                        await invoke<string>('get_credential', { account: `ai_apikey_${p.id}` });
                        enabledProviders.push(p.id);
                    } catch {
                        // No API key configured
                    }
                }
            }
            if (current !== loadModelsGenerationRef.current) return;

            settings.providers
                .filter(p => enabledProviders.includes(p.id))
                .forEach(provider => {
                    const providerModels = settings.models.filter(
                        m => m.providerId === provider.id && m.isEnabled
                    );
                    providerModels.forEach(model => {
                        models.push({
                            providerId: provider.id,
                            providerName: provider.name,
                            providerType: provider.type,
                            modelId: model.id,
                            modelName: model.name,
                            displayName: model.displayName,
                        });
                    });
                });

            const defaultModel = models.find(m => {
                const settingsModel = settings.models.find(sm => sm.id === m.modelId);
                return settingsModel?.isDefault;
            }) || models[0] || null;
            setCachedAiSettings(settings);
            setAvailableModels(models);
            setSelectedModel(selected => selected
                ? models.find(m => m.modelId === selected.modelId && m.providerId === selected.providerId) || defaultModel
                : defaultModel);
        } catch (e) {
            logger.error('[AIChat] Failed to load AI settings:', e);
        }
    }, []);

    useEffect(() => {
        const unsubscribe = onVaultReady(() => { void loadModels(); });
        return () => { loadModelsGenerationRef.current++; unsubscribe(); };
    }, [loadModels]);

    // Initial load and reload when settings close
    useEffect(() => {
        if (!showSettings) void loadModels();
    }, [showSettings, loadModels]);

    // Load chat history on mount
    useEffect(() => { loadChatHistory(); }, [loadChatHistory]);

    // F2: Auto-apply retention policy on startup (once per mount)
    const retentionAppliedRef = useRef(false);
    useEffect(() => {
        if (retentionAppliedRef.current) return;
        const days = cachedAiSettings?.advancedSettings?.chatHistoryRetentionDays;
        if (days && days > 0) {
            retentionAppliedRef.current = true;
            cleanupHistory(days).then(deleted => {
                if (deleted > 0) {
                    logger.info(`Retention auto-cleanup: removed ${deleted} sessions older than ${days} days`);
                    loadChatHistory(true);
                }
            });
        }
    }, [cachedAiSettings?.advancedSettings?.chatHistoryRetentionDays, loadChatHistory]);

    // Listen for "Ask AeroAgent" events from Monaco editor and context menus
    useEffect(() => {
        const handleAskAgent = (e: Event) => {
            const detail = (e as CustomEvent).detail;
            const { code, fileName, context } = detail;

            let contextText: string;
            if (context === 'file') {
                // From file context menu: ask about the file
                const filePath = detail.filePath || fileName;
                contextText = `Analyze file: \`${filePath}\`\n\n`;
            } else {
                // From Monaco editor: include code snippet
                const language = fileName.split('.').pop() || 'text';
                const trimmedCode = code.length > 2000 ? code.slice(0, 2000) + '\n// ...(truncated)' : code;
                contextText = `Regarding this code from \`${fileName}\`:\n\`\`\`${language}\n${trimmedCode}\n\`\`\`\n\n`;
            }
            setInput(contextText);
            // Focus the input
            setTimeout(() => {
                if (inputRef.current) {
                    inputRef.current.focus();
                    inputRef.current.style.height = 'auto';
                    inputRef.current.style.height = Math.min(inputRef.current.scrollHeight, 120) + 'px';
                }
            }, 100);
        };
        window.addEventListener('aeroagent-ask', handleAskAgent);
        return () => window.removeEventListener('aeroagent-ask', handleAskAgent);
    }, []);

    // Auto-index workspace for RAG context (fix M-011: debounce + cache by path)
    // B07: Gated by enableAutoRAGIndexing setting (default: true for backward compat)
    useEffect(() => {
        const autoRAG = cachedAiSettings?.advancedSettings?.enableAutoRAGIndexing ?? true;
        if (!autoRAG) { ragIndexRef.current = null; ragIndexedPathRef.current = null; return; }
        const indexPath = localPath; // Only index local paths - remote paths are not accessible to rag_index
        if (!indexPath) { ragIndexRef.current = null; ragIndexedPathRef.current = null; return; }
        // Cache: don't re-index same path
        if (ragIndexedPathRef.current === indexPath) return;
        const timer = setTimeout(() => {
            invoke('execute_ai_tool', {
                toolName: 'rag_index',
                args: { path: indexPath, recursive: true, max_files: 100 },
                contextLocalPath: localPath || undefined,
                sessionId: activeConversationId || undefined,
            }).then((result: unknown) => {
                ragIndexRef.current = result as Record<string, unknown>;
                ragIndexedPathRef.current = indexPath;
            }).catch(() => {
                ragIndexRef.current = null;
                ragIndexedPathRef.current = null;
            });
        }, 1000);
        return () => clearTimeout(timer);
    }, [localPath, cachedAiSettings?.advancedSettings?.enableAutoRAGIndexing, activeConversationId]);

    // Phase 3: Auto-detect project context (#66)
    useEffect(() => {
        if (!projectPath) { projectContextRef.current = null; return; }
        const timer = setTimeout(() => {
            detectProjectContext(projectPath).then(ctx => {
                projectContextRef.current = ctx;
            });
        }, 500);
        return () => clearTimeout(timer);
    }, [projectPath]);

    // Phase 3: Fetch git context (#70)
    useEffect(() => {
        if (!projectPath) { gitSummaryRef.current = null; gitBranchRef.current = null; return; }
        const timer = setTimeout(() => {
            fetchGitContext(projectPath).then(result => {
                if (result) {
                    gitSummaryRef.current = result.summary;
                    gitBranchRef.current = result.branch;
                } else {
                    gitSummaryRef.current = null;
                    gitBranchRef.current = null;
                }
            });
        }, 800);
        return () => clearTimeout(timer);
    }, [projectPath]);

    // Phase 3: Scan file imports when editor file changes (#67)
    useEffect(() => {
        if (!editorFilePath) { fileImportsRef.current = []; return; }
        fetchFileImports(editorFilePath).then(imports => {
            fileImportsRef.current = imports;
        });
    }, [editorFilePath]);

    const setTemporaryVoiceStatus = useCallback((message: string | null, timeoutMs = 4000) => {
        if (voiceStatusTimeoutRef.current !== null) {
            window.clearTimeout(voiceStatusTimeoutRef.current);
            voiceStatusTimeoutRef.current = null;
        }
        setVoiceStatus(message);
        if (message && timeoutMs > 0) {
            voiceStatusTimeoutRef.current = window.setTimeout(() => {
                setVoiceStatus(null);
                voiceStatusTimeoutRef.current = null;
            }, timeoutMs);
        }
    }, []);

    const resizeComposer = useCallback(() => {
        if (!inputRef.current) return;
        inputRef.current.style.height = 'auto';
        inputRef.current.style.height = `${Math.min(inputRef.current.scrollHeight, 120)}px`;
    }, []);

    const appendTranscriptToComposer = useCallback((transcript: string) => {
        const trimmed = transcript.trim();
        if (!trimmed) return;
        setInput(prev => `${prev}${prev ? ' ' : ''}${trimmed}`);
        requestAnimationFrame(() => {
            resizeComposer();
            inputRef.current?.focus();
        });
    }, [resizeComposer]);

    const cleanupVoiceCapture = useCallback(async () => {
        const current = voiceCaptureRef.current;
        current.processor?.disconnect();
        current.source?.disconnect();
        current.sink?.disconnect();
        current.stream?.getTracks().forEach(track => track.stop());
        if (current.audioContext) {
            await current.audioContext.close().catch(() => undefined);
        }
        voiceCaptureRef.current = {
            stream: null,
            audioContext: null,
            source: null,
            processor: null,
            sink: null,
            sampleRate: VOICE_SAMPLE_RATE,
        };
    }, []);

    const transcribeRecordedAudio = useCallback(async (chunks: Float32Array[], sourceRate: number) => {
        const merged = mergeAudioChunks(chunks);
        if (merged.length === 0) {
            setTemporaryVoiceStatus(t('ai.voiceNoAudio'), 3000);
            return;
        }

        setIsTranscribingAudio(true);
        try {
            const speechStatus = await invoke<SpeechModelStatus>('speech_model_status');
            if (!speechStatus.available) {
                setVoiceStatus(t('ai.voiceDownloadingModel'));
                await invoke<SpeechModelStatus>('download_speech_model');
            }

            setVoiceStatus(t('ai.transcribingLocally'));
            const pcm16k = resampleAudio(merged, sourceRate, VOICE_SAMPLE_RATE);
            const wavBytes = encodeWav(pcm16k, VOICE_SAMPLE_RATE);
            const audioBase64 = bytesToBase64(wavBytes);
            const result = await invoke<SpeechTranscriptionResult>('speech_to_text', {
                audioBase64,
                language: normalizeSpeechLanguage(navigator.language),
            });

            if (!result.text.trim()) {
                setTemporaryVoiceStatus(t('ai.voiceNoSpeech'), 3500);
                return;
            }

            appendTranscriptToComposer(result.text);
            setTemporaryVoiceStatus(
                result.language ? t('ai.voiceReadyLanguage', { language: result.language }) : t('ai.voiceReady'),
                2500,
            );
        } catch (error) {
            const message = error instanceof Error ? error.message : String(error);
            setTemporaryVoiceStatus(message || t('ai.voiceTranscriptionFailed'), 5000);
        } finally {
            setIsTranscribingAudio(false);
        }
    }, [appendTranscriptToComposer, setTemporaryVoiceStatus, t]);

    const stopListeningSession = useCallback(async (shouldTranscribe: boolean) => {
        const chunks = recordedChunksRef.current;
        const sourceRate = voiceCaptureRef.current.sampleRate || VOICE_SAMPLE_RATE;
        recordedChunksRef.current = [];
        await cleanupVoiceCapture();
        setIsListening(false);
        if (shouldTranscribe) {
            await transcribeRecordedAudio(chunks, sourceRate);
        }
    }, [cleanupVoiceCapture, transcribeRecordedAudio]);

    const voiceSupported = typeof window !== 'undefined'
        && typeof navigator !== 'undefined'
        && !!navigator.mediaDevices?.getUserMedia
        && ('AudioContext' in window || 'webkitAudioContext' in (window as Window & typeof globalThis & { webkitAudioContext?: typeof AudioContext }));

    const toggleListening = useCallback(async () => {
        if (!voiceSupported || isTranscribingAudio) return;

        if (isListening) {
            await stopListeningSession(true);
            return;
        }

        try {
            setVoiceStatus(t('ai.voiceListeningLocally'));
            const stream = await navigator.mediaDevices.getUserMedia({
                audio: {
                    channelCount: 1,
                    echoCancellation: true,
                    noiseSuppression: true,
                    autoGainControl: true,
                },
            });
            const AudioContextCtor = window.AudioContext
                || (window as Window & typeof globalThis & { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
            if (!AudioContextCtor) {
                throw new Error(t('ai.speechNotSupported'));
            }

            const audioContext = new AudioContextCtor();
            await audioContext.resume();
            const source = audioContext.createMediaStreamSource(stream);
            const processor = audioContext.createScriptProcessor(4096, 1, 1);
            const sink = audioContext.createGain();
            sink.gain.value = 0;

            recordedChunksRef.current = [];
            processor.onaudioprocess = (event: AudioProcessingEvent) => {
                const inputChannel = event.inputBuffer.getChannelData(0);
                recordedChunksRef.current.push(new Float32Array(inputChannel));
            };

            source.connect(processor);
            processor.connect(sink);
            sink.connect(audioContext.destination);

            voiceCaptureRef.current = {
                stream,
                audioContext,
                source,
                processor,
                sink,
                sampleRate: audioContext.sampleRate,
            };
            setIsListening(true);
        } catch (error) {
            await cleanupVoiceCapture();
            setIsListening(false);
            const message = error instanceof Error ? error.message : String(error);
            setTemporaryVoiceStatus(message || t('ai.voiceMicrophoneFailed'), 5000);
        }
    }, [cleanupVoiceCapture, isListening, isTranscribingAudio, setTemporaryVoiceStatus, stopListeningSession, t, voiceSupported]);

    useEffect(() => () => {
        if (voiceStatusTimeoutRef.current !== null) {
            window.clearTimeout(voiceStatusTimeoutRef.current);
        }
        void cleanupVoiceCapture();
    }, [cleanupVoiceCapture]);

    // The turn, the delegation or the approval on screen was for a connection,
    // or an account, that is no longer the one in use. It is not resumed.
    const turnInProgressRef = useRef(false);
    useLayoutEffect(() => {
        turnInProgressRef.current = isLoading || pendingToolCalls.length > 0;
    }, [isLoading, pendingToolCalls]);
    const endTurnOfPreviousTarget = useCallback(() => {
        const interrupted = turnInProgressRef.current;
        cancelActiveStream();
        setPendingToolCalls([]);
        if (!interrupted) return;
        turnInProgressRef.current = false;
        dispatchAIStatus('idle');
        setMessages(prev => [...prev, {
            id: crypto.randomUUID(),
            role: 'assistant',
            content: t('ai.turnStoppedByConnection'),
            timestamp: new Date(),
        }]);
    }, [cancelActiveStream, setMessages, t]);

    // In the layout phase: an answer that arrives between the paint of the lock
    // and an effect would still be handled as one of the turn.
    useLayoutEffect(() => {
        if (appLocked) endTurnOfPreviousTarget();
    // Only the lock itself ends a turn, not a new identity of the callback.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [appLocked]);

    const endTurnRef = useRef(endTurnOfPreviousTarget);
    useLayoutEffect(() => { endTurnRef.current = endTurnOfPreviousTarget; }, [endTurnOfPreviousTarget]);
    useEffect(() => {
        const onProfilesChanged = (event: Event) => {
            if (!(event as CustomEvent<{ accountChanged?: boolean }>).detail?.accountChanged) return;
            // What one account allowed for the chat does not hold for the next.
            sessionApprovedToolsRef.current.clear();
            endTurnRef.current();
        };
        window.addEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
        return () => window.removeEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
    }, []);
    // The preview of an edit reads the file before the approval: a call of the
    // turn as the others, so Stop ends it and a refused connection ends the turn.
    const previewEdit = useCallback(async (args: Record<string, unknown>): Promise<unknown> => {
        const turn = activeTurnRef.current;
        try {
            return await invoke('execute_ai_tool', {
                toolName: 'preview_edit',
                args,
                sessionId: activeConversationId || undefined,
                turnId: turn ?? undefined,
                expectedGuiTarget: await turnTargetsRef.current.of(turn),
                expectedAccount: await turnTargetsRef.current.accountOf(turn),
            });
        } catch (error) {
            if (turn && turn === activeTurnRef.current && isTargetChangedRefusal(error)) endTurnRef.current();
            throw error;
        }
    }, [activeConversationId]);

    // Execute a tool via unified provider-agnostic command (built-in or plugin)
    // Typed registry ownership chooses dispatch; backend approval remains authoritative.
    const executeToolByName = async (
        toolName: string,
        args: Record<string, unknown>,
        options: ExecuteToolOptions = {},
    ): Promise<unknown> => {
        const entry = resolveRegisteredTool(toolRegistryRef.current, toolName);
        if (!entry) throw new Error(t('ai.error.unknownToolIdentity'));
        const assertCurrent = () => assertToolExecutionCurrent(entry, toolRegistryRef.current, options.turnScope, activeTurnRef.current, {
            turnExpired: t('ai.error.toolTurnExpired'),
            identityChanged: t('ai.error.toolIdentityChanged'),
        });
        assertCurrent();
        const turnId = options.turnScope ?? chatRequestsRef.current.turnId() ?? undefined;
        if (entry.source.kind === 'discovery') {
            const exposure = toolExposureRef.current;
            if (!exposure || exposure.scope !== activeTurnRef.current) throw new Error(t('ai.error.toolDiscoveryExpired'));
            return exposure.search(args.query);
        }
        const isBuiltIn = entry.source.kind === 'builtin';
        if (!isBuiltIn) {
            const plugin = entry.source.kind === 'plugin' ? entry.source : undefined;
            if (plugin) {
                const invokePluginTool = async (approvalGrantId?: string): Promise<unknown> => {
                    assertCurrent();
                    dispatchAIStatus('tool-execution');
                    options.onStart?.();
                    try {
                        return await invoke('execute_plugin_tool', {
                            pluginId: plugin.ownerId,
                            toolName: plugin.toolName,
                            argsJson: JSON.stringify(args),
                            sessionId: activeConversationId || undefined,
                            approvalGrantId,
                        });
                    } finally {
                        dispatchAIStatus('streaming');
                    }
                };

                const preparePluginApproval = async (): Promise<BackendApprovalPreparation> => {
                    assertCurrent();
                    return await invoke<BackendApprovalPreparation>('prepare_plugin_tool_approval', {
                        pluginId: plugin.ownerId,
                        toolName: plugin.toolName,
                        argsJson: JSON.stringify(args),
                        sessionId: activeConversationId || undefined,
                    });
                };

                const initialPreparation = await preparePluginApproval();
                if (!initialPreparation.approvalRequired) {
                    return await invokePluginTool();
                }

                return await runSerializedBackendApproval(async () => {
                    const preparation = await preparePluginApproval();
                    if (!preparation.approvalRequired) {
                        return await invokePluginTool();
                    }

                    if (!preparation.requestId) {
                        throw new Error('Secure backend approval request could not be created for the plugin tool.');
                    }

                    const mode = agentModeRef.current;
                    const skipNativeDialog = !!options.panelApproved && (mode === 'expert' || mode === 'extreme');

                    assertCurrent();
                    const grant = await invoke<BackendApprovalGrant>('grant_ai_tool_approval', {
                        requestId: preparation.requestId,
                        rememberForSession: !!options.rememberForSession && preparation.allowSessionGrant,
                        skipNativeDialog,
                        turnId,
                    });

                    if (!grant.approved || !grant.grantId) {
                        throw new ToolDeniedError('Operation was not approved in the approval window.');
                    }

                    return await invokePluginTool(grant.grantId);
                });
            }
        }

        if (entry.source.kind === 'mcp') {
            const mode = agentModeRef.current;
            dispatchAIStatus('tool-execution');
            try {
                return await runMcpTool(invoke, {
                    source: entry.source,
                    args,
                    sessionId: activeConversationId || undefined,
                    turnId,
                    skipNativeDialog: !!options.panelApproved && (mode === 'expert' || mode === 'extreme'),
                    assertCurrent,
                    onStart: options.onStart,
                    serialize: runSerializedBackendApproval,
                    notApproved: 'Operation was not approved in the approval window.',
                });
            } catch (cause) {
                const code = typeof cause === 'string' ? cause : cause instanceof Error ? cause.message : '';
                if (!/^MCP_[A-Z_]+$/.test(code)) throw cause;
                // A changed binding or schema means the offered snapshot is old.
                if (['MCP_CONFIG_STALE_REVISION', 'MCP_TOOL_SCHEMA_CHANGED', 'MCP_OAUTH_REQUIRED'].includes(code)) notifyMcpServersChanged();
                throw new Error(describeMcpError(t, code));
            } finally {
                dispatchAIStatus('streaming');
            }
        }

        if (!isBuiltIn) throw new Error('Tool is not a backend operation');

        const invokeBuiltInTool = async (approvalGrantId?: string): Promise<unknown> => {
            assertCurrent();
            dispatchAIStatus('tool-execution');
            try {
                const run = async () => {
                    const target = await turnTargetsRef.current.of(turnId);
                    const account = await turnTargetsRef.current.accountOf(turnId);
                    assertCurrent();
                    options.onStart?.();
                    return await invoke<unknown>('execute_ai_tool', {
                        toolName,
                        args,
                        contextLocalPath: localPath || undefined,
                        sessionId: activeConversationId || undefined,
                        approvalGrantId,
                        turnId,
                        expectedGuiTarget: target,
                        expectedAccount: account,
                    });
                };
                return toolName === 'gui_run'
                    ? await turnTargetsRef.current.followGuiRun(turnId, run)
                    : await run();
            } finally {
                // A turn stopped meanwhile has nothing left to stream.
                if (activeTurnRef.current === turnId) dispatchAIStatus('streaming');
                else if (!activeTurnRef.current) dispatchAIStatus('idle');
            }
        };

        const prepareApproval = async (): Promise<BackendApprovalPreparation> => {
            assertCurrent();
            return await invoke<BackendApprovalPreparation>('prepare_ai_tool_approval', {
                toolName,
                args,
                contextLocalPath: localPath || undefined,
                sessionId: activeConversationId || undefined,
                expectedGuiTarget: await turnTargetsRef.current.of(turnId),
                expectedAccount: await turnTargetsRef.current.accountOf(turnId),
            });
        };

        const initialPreparation = await prepareApproval();
        if (!initialPreparation.approvalRequired) {
            return await invokeBuiltInTool();
        }

        return await runSerializedBackendApproval(async () => {
            const preparation = await prepareApproval();
            if (!preparation.approvalRequired) {
                return await invokeBuiltInTool();
            }

            if (!preparation.requestId) {
                throw new Error('Secure backend approval request could not be created.');
            }

            // In expert mode, the user already confirmed via the approval panel -
            // skip the native OS dialog to avoid double-confirmation. The backend
            // still opens its window for a tool that needs it on every call
            // (delete, shell, any High tool): the webview alone cannot approve one.
            // In safe/normal mode, always show both (defense in depth).
            // In extreme mode, tools are auto-approved so panelApproved is never true here.
            const mode = agentModeRef.current;
            const skipNativeDialog = !!options.panelApproved && (mode === 'expert' || mode === 'extreme');

            assertCurrent();
            const grant = await invoke<BackendApprovalGrant>('grant_ai_tool_approval', {
                requestId: preparation.requestId,
                rememberForSession: !!options.rememberForSession && preparation.allowSessionGrant,
                skipNativeDialog,
                turnId,
            });

            if (!grant.approved || !grant.grantId) {
                throw new ToolDeniedError('Operation was not approved in the approval window.');
            }

            return await invokeBuiltInTool(grant.grantId);
        });
    };

    // Execute a tool
    const executeTool = async (
        toolCall: AgentToolCall,
        _macroDepth = 0,
        _stepCounter?: MacroStepCounter,
        options: ExecuteToolOptions = {},
    ): Promise<ToolOutcome> => {
        // The plan pipeline is still awaiting this call when Stop or a new chat
        // replaces the active turn. A result, a retry or an error published
        // afterwards would be appended to the chat that replaced the plan.
        const publishToolMessage = (message: Message): boolean => {
            if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) return false;
            setMessages(prev => [...prev, message]);
            setPendingToolCalls([]);
            return true;
        };
        // Shows a failure in the chat and hands the model the same reason.
        const failTool = (reason: string, shown = reason, refusedTools?: string[]): ToolOutcome => publishToolMessage({
            id: crypto.randomUUID(),
            role: 'assistant',
            content: shown,
            toolName: toolCall.toolName,
            refusedTools,
            timestamp: new Date(),
        }) ? toolFailed(reason) : TOOL_CANCELLED;
        if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) {
            return TOOL_CANCELLED;
        }
        const registered = resolveRegisteredTool(toolRegistryRef.current, toolCall.toolName);
        const tool = registered?.tool;

        // Handle macro tool calls
        if (registered?.source.kind === 'macro') {
            if (_macroDepth >= 5) {
                return failTool('Macro recursion limit exceeded (max depth: 5)');
            }

            // Initialize step counter at top-level macro call
            const stepCounter = _stepCounter || createMacroStepCounter();

            const macro = registered.source.macro;
            const macroName = macro.name;
            if (!macro) {
                return failTool(`Unknown macro: ${macroName}`);
            }

            // Resolve template variables and execute steps sequentially
            const steps = resolveMacroSteps(macro, toolCall.args);
            for (const step of steps) {
                const resolved = resolveMacroStep(toolRegistryRef.current, step.toolName);
                if (!resolved) {
                    if (options.macroState) options.macroState.failed = true;
                    return toolFailed(`unknown or ambiguous macro step ${step.toolName}`);
                }
                step.toolName = resolved.tool.name;
            }
            // Check for unresolved template variables
            const unresolvedVars = steps.flatMap(s =>
                Object.entries(s.args)
                    .filter(([_, v]) => /\{\{\w+\}\}/.test(v))
                    .map(([k, v]) => `${s.toolName}.${k}=${v}`)
            );
            if (unresolvedVars.length > 0) {
                return failTool(`Macro "${macroName}" has unresolved variables: ${unresolvedVars.join(', ')}`);
            }

            let lastResult = toolFailed(`macro ${macroName} has no steps`);
            const macroState = options.macroState || { failed: false };
            for (const step of steps) {
                if (options.turnScope && activeTurnRef.current !== options.turnScope) return TOOL_CANCELLED;
                if (++stepCounter.total > MAX_TOTAL_MACRO_STEPS) {
                    return failTool(`Maximum macro execution steps (${MAX_TOTAL_MACRO_STEPS}) exceeded`);
                }
                // The wrapper is conservative; each child still obtains its own backend
                // approval. Never manufacture a native child call/result ID in this loop.
                const stepCall: AgentToolCall = {
                    id: crypto.randomUUID(),
                    toolName: step.toolName,
                    args: step.args,
                    status: 'approved',
                };
                lastResult = await executeTool(stepCall, _macroDepth + 1, stepCounter, { turnScope: options.turnScope, macroState });
                if (!toolRan(lastResult) || macroState.failed || options.turnScope && activeTurnRef.current !== options.turnScope) break;
            }
            return lastResult;
        }

        if (!tool) {
            // Only remove the unknown tool from pending, not the entire batch
            setPendingToolCalls(prev => prev.filter(tc => tc.toolName !== toolCall.toolName || tc.id !== toolCall.id));
            return toolFailed(`unknown tool ${toolCall.toolName}`);
        }

        if (toolCall.toolName === 'agent_memory_write' && !projectPath) {
            if (options.macroState) options.macroState.failed = true;
            return failTool(t('ai.error.noProjectContext'));
        }
        const executionArgs = toolCall.toolName === 'agent_memory_write'
            ? { ...toolCall.args, project_path: projectPath }
            : toolCall.args;

        const run = toolRunsRef.current!.open(toolCall.toolName, options.turnScope);
        const runTool = async () => {
            try {
                const result = await executeToolByName(toolCall.toolName, executionArgs, { ...options, onStart: run.started });
                run.ended(resultReportsFailure(result) ? 'failed' : 'finished');
                return result;
            } catch (error: unknown) {
                if (!stoppedWaiting(error)) run.ended('failed');
                throw error;
            }
        };
        try {
            // Read before it runs: another tool of the same step can move the
            // turn to another connection, and the plan was not made for that.
            const reviewedFor = toolCall.toolName === 'generate_transfer_plan' ? await turnTargetsRef.current.held(options.turnScope) : undefined;
            const result = await runTool();
            if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) {
                return TOOL_CANCELLED;
            }

            if (toolCall.toolName === 'agent_memory_write') {
                await refreshAgentMemory(10);
                if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) {
                    return TOOL_CANCELLED;
                }
            }

            // shell_execute: show command in the visible terminal for user awareness (display only, NOT re-executed)
            if (toolCall.toolName === 'shell_execute' && result && typeof result === 'object') {
                const cmd = (result as Record<string, unknown>).command as string;
                if (cmd) {
                    sendTerminalCommand({ command: cmd, displayOnly: true });
                    window.dispatchEvent(new CustomEvent('devtools-panel-ensure', { detail: 'terminal' }));
                }
            }
            const formattedResult = formatToolResult(toolCall.toolName, result);
            const transferPlanData = toolCall.toolName === 'generate_transfer_plan' && result && typeof result === 'object' && isTransferPlan(result)
                ? ({ kind: 'transfer_plan', plan: result } as TransferPlanResultData)
                : undefined;
            const codingPatchResultData = buildCodingPatchResultData(toolCall.toolName, result, executionArgs);
            const codingCheckpointRestoreResultData = buildCodingCheckpointRestoreResultData(toolCall.toolName, result, executionArgs);
            const codingGitResultData = buildCodingGitResultData(toolCall.toolName, result, executionArgs);
            const codingRunCheckResultData = buildCodingRunCheckResultData(toolCall.toolName, result);
            const codingGitHistoryResultData = buildCodingGitHistoryResultData(toolCall.toolName, result);
            const codingVerifyResultData = buildCodingVerifyResultData(toolCall.toolName, result);
            const codingDiagnosticsResultData = buildCodingDiagnosticsResultData(toolCall.toolName, result);
            const codingSearchResultData = buildCodingSearchResultData(toolCall.toolName, result);
            const codingToolResultData = codingPatchResultData ?? codingCheckpointRestoreResultData ?? codingGitResultData ?? codingRunCheckResultData ?? codingGitHistoryResultData ?? codingVerifyResultData ?? codingDiagnosticsResultData ?? codingSearchResultData;
            const toolResultData = transferPlanData ?? codingToolResultData;

            // Check for soft failures (tool returned success: false)
            if (result && typeof result === 'object' && 'success' in (result as Record<string, unknown>) && !(result as Record<string, unknown>).success) {
                if (options.macroState) options.macroState.failed = true;
                const reported = String(
                    (result as Record<string, unknown>).message
                    || (codingToolResultData ? 'Coding tool validation failed' : t('ai.error.operationFailed')),
                );
                const softError = safeToolError(reported);
                const strategy = analyzeToolError(toolCall.toolName, toolCall.args, softError);

                const errorMessage: Message = {
                    id: crypto.randomUUID(),
                    role: 'assistant',
                    content: codingToolResultData
                        ? formattedResult
                        : `Tool returned failure: ${softError}\n\n**Suggestion**: ${strategy.suggestion}`,
                    timestamp: new Date(),
                    toolName: toolCall.toolName,
                    toolResultData: codingToolResultData,
                };
                if (!publishToolMessage(errorMessage)) return TOOL_CANCELLED;

                // Inject suggestion into multi-step context if active
                if (strategy.suggestedTool && multiStepContextRef.current && !hasStructuredTurn(multiStepContextRef.current.messageHistory)) {
                    multiStepContextRef.current.messageHistory.push({
                        role: 'assistant',
                        content: `Tool "${toolCall.toolName}" failed: ${softError}. Suggested recovery: use "${strategy.suggestedTool}".`,
                    });
                }

                // A coding result keeps its source text as it is, like a successful one.
                if (codingToolResultData) return { content: formattedResult, status: 'reported' };
                return { content: signInRefused(reported) ? softError : redactCredentials(formattedResult), status: 'reported' };
            }

            const resultMessage: Message = {
                id: crypto.randomUUID(),
                role: 'assistant',
                content: formattedResult,
                toolName: toolCall.toolName,
                timestamp: new Date(),
                toolResultData,
            };
            if (!publishToolMessage(resultMessage)) return TOOL_CANCELLED;
            if (reviewedFor && transferPlanData) reviewedPlans.set(resultMessage.id, reviewedFor);

            // Refresh file panels after mutation tools
            const mutationTarget = getMutationTargetForTool(toolCall.toolName, executionArgs);
            if (mutationTarget && onFileMutation) {
                onFileMutation(mutationTarget);
            }

            // Notify Monaco editor of file change for live sync
            if (toolCall.toolName === 'local_edit' || toolCall.toolName === 'local_write') {
                const changedPath = (toolCall.args.path as string) || '';
                if (changedPath) {
                    window.dispatchEvent(new CustomEvent('file-changed', { detail: { path: changedPath } }));
                    // Invalidate cached project context when config files are modified
                    const configFiles = ['package.json', 'Cargo.toml', 'composer.json', 'pyproject.toml', 'go.mod', 'pom.xml', 'build.gradle'];
                    const ruleFiles = ['AGENTS.md', 'CLAUDE.md', '.cursorrules', '.github/copilot-instructions.md'];
                    if (configFiles.some(cf => changedPath.endsWith(cf))) {
                        invalidateProjectCache();
                    }
                    if (ruleFiles.some(rf => changedPath.endsWith(rf))) {
                        invalidateCodingRulesCache();
                    }
                }
            }

            return { content: formattedResult, status: resultReportsFailure(result) ? 'reported' : 'ok' };
        } catch (error: unknown) {
            if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) {
                if (options.macroState) options.macroState.failed = true;
                return TOOL_CANCELLED;
            }
            const rawError = toolErrorText(error);
            // The chat shows it, and the next message sends the chat to the model.
            const errorStr = safeToolError(rawError);
            if (options.turnScope && isTargetChangedRefusal(rawError)) {
                if (options.macroState) options.macroState.failed = true;
                endTurnOfPreviousTarget();
                return TOOL_TARGET_CHANGED;
            }
            if (error instanceof ToolDeniedError) {
                if (options.macroState) options.macroState.failed = true;
                return failTool(errorStr, `Tool failed: ${errorStr}`, [toolCall.toolName]) === TOOL_CANCELLED ? TOOL_CANCELLED : TOOL_DENIED;
            }
            const strategy = analyzeToolError(toolCall.toolName, toolCall.args, errorStr);

            // Auto-retry for transient errors
            if (strategy.autoRetry && strategy.canRetry) {
                try {
                    const retryResult = await withRetry(
                        runTool,
                        strategy.maxRetries || 3,
                    );
                    if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) {
                        return TOOL_CANCELLED;
                    }
                    const retryFormatted = formatToolResult(toolCall.toolName, retryResult);
                    const retryPatchResultData = buildCodingPatchResultData(toolCall.toolName, retryResult, executionArgs);
                    const retryCheckpointRestoreResultData = buildCodingCheckpointRestoreResultData(toolCall.toolName, retryResult, executionArgs);
                    const retryGitResultData = buildCodingGitResultData(toolCall.toolName, retryResult, executionArgs);
                    const retryRunCheckResultData = buildCodingRunCheckResultData(toolCall.toolName, retryResult);
                    const retryGitHistoryResultData = buildCodingGitHistoryResultData(toolCall.toolName, retryResult);
                    const retryVerifyResultData = buildCodingVerifyResultData(toolCall.toolName, retryResult);
                    const retryDiagnosticsResultData = buildCodingDiagnosticsResultData(toolCall.toolName, retryResult);
                    const retrySearchResultData = buildCodingSearchResultData(toolCall.toolName, retryResult);
                    const retryCodingToolResultData = retryPatchResultData ?? retryCheckpointRestoreResultData ?? retryGitResultData ?? retryRunCheckResultData ?? retryGitHistoryResultData ?? retryVerifyResultData ?? retryDiagnosticsResultData ?? retrySearchResultData;
                    const retryMsg: Message = {
                        id: crypto.randomUUID(),
                        role: 'assistant',
                        content: retryFormatted,
                        toolName: toolCall.toolName,
                        toolResultData: retryCodingToolResultData,
                        timestamp: new Date(),
                    };
                    if (!publishToolMessage(retryMsg)) return TOOL_CANCELLED;

                    const mutationTarget = getMutationTargetForTool(toolCall.toolName, executionArgs);
                    if (mutationTarget && onFileMutation) onFileMutation(mutationTarget);

                    return { content: retryFormatted, status: resultReportsFailure(retryResult) ? 'reported' : 'ok' };
                } catch (retryError: unknown) {
                    // Retry exhausted, fall through to error display. Only now has the
                    // step failed: a macro keeps going when an automatic retry recovers.
                    if (!toolOutputBelongsToActiveTurn(options.turnScope, activeTurnRef.current)) {
                        if (options.macroState) options.macroState.failed = true;
                        return TOOL_CANCELLED;
                    }
                    if (options.macroState) options.macroState.failed = true;
                    const rawExhausted = toolErrorText(retryError);
                    const exhaustedStr = safeToolError(rawExhausted);
                    if (options.turnScope && isTargetChangedRefusal(rawExhausted)) {
                        endTurnOfPreviousTarget();
                        return TOOL_TARGET_CHANGED;
                    }
                    // The new try asked for its own approval, and the user said no.
                    if (retryError instanceof ToolDeniedError) {
                        return failTool(exhaustedStr, `Tool failed: ${exhaustedStr}`, [toolCall.toolName]) === TOOL_CANCELLED ? TOOL_CANCELLED : TOOL_DENIED;
                    }
                    return failTool(exhaustedStr, `Tool failed after retries: ${exhaustedStr}\n\n**Suggestion**: ${strategy.suggestion}`);
                }
            }

            // Non-retryable error
            if (options.macroState) options.macroState.failed = true;
            const outcome = failTool(errorStr, `Tool failed: ${errorStr}\n\n**Suggestion**: ${strategy.suggestion}`);
            if (outcome === TOOL_CANCELLED) return outcome;

            // Inject suggestion into multi-step context
            if (strategy.suggestedTool && multiStepContextRef.current && !hasStructuredTurn(multiStepContextRef.current.messageHistory)) {
                multiStepContextRef.current.messageHistory.push({
                    role: 'assistant',
                    content: `Tool "${toolCall.toolName}" failed: ${errorStr}. Suggested recovery: use "${strategy.suggestedTool}" with args ${JSON.stringify(strategy.suggestedArgs || {})}.`,
                });
            }

            return outcome;
        } finally {
            run.close();
        }
    };

    // An approved call can no longer be refused: its buttons go while it runs.
    const showRunning = (approved: AgentToolCall[]) => setPendingToolCalls(calls => calls.map(call =>
        approved.some(({ id }) => id === call.id) ? { ...call, status: 'executing' } : call));
    const toolRunning = pendingToolCalls.some(call => call.status === 'executing');

    // What starts a turn of its own ends the one whose approval is still on
    // screen, as a new message does: approved later, it would have no turn, and
    // no connection, to run on. The chat says that its request was cancelled.
    const leaveTurnOnScreen = useCallback(() => {
        cancelActiveStream();
        setPendingToolCalls([]);
        if (pendingToolCalls.length === 0) return;
        setMessages(prev => [...prev, {
            id: crypto.randomUUID(),
            role: 'assistant',
            content: t('ai.mcpClient.errors.toolCancelled'),
            timestamp: new Date(),
        }]);
    }, [cancelActiveStream, pendingToolCalls, setMessages, t]);

    const executeTransferPlan = useCallback(async (messageId: string, plan: TransferPlan, selectedOperationIds: string[]) => {
        if (isLoading) return;
        const selectedSet = new Set(selectedOperationIds);
        const selectedOperations = plan.operations.filter(op => op.category !== 'prepare' && selectedSet.has(op.id));
        if (selectedOperations.length === 0) {
            setMessages(prev => [...prev, {
                id: crypto.randomUUID(),
                role: 'assistant',
                content: 'No transfer operations selected.',
                timestamp: new Date(),
            }]);
            return;
        }

        const requiredIds = new Set<string>(selectedOperationIds);
        let changed = true;
        while (changed) {
            changed = false;
            for (const operation of plan.operations) {
                if (!requiredIds.has(operation.id)) continue;
                for (const dependency of operation.dependsOn || []) {
                    if (!requiredIds.has(dependency)) {
                        requiredIds.add(dependency);
                        changed = true;
                    }
                }
            }
        }

        const plannedCalls: AgentToolCall[] = plan.operations
            .filter(operation => requiredIds.has(operation.id))
            .map(operation => ({
                id: operation.id,
                toolName: operation.toolName,
                args: operation.args,
                dependsOn: operation.dependsOn,
                status: 'approved',
            }));

        // A plan is its own turn (M9): without one its calls ran under
        // whatever turn the chat was on, Stop could not reach them, and a
        // later chat would have adopted the ones still queued.
        leaveTurnOnScreen();
        const turnScope = crypto.randomUUID();
        activeTurnRef.current = turnScope;
        chatRequestsRef.current.setTurn(turnScope);
        // On the server it was reviewed for, not on the one open by now.
        turnTargetsRef.current.start(turnScope, reviewedPlans.get(messageId) ?? {});
        setExecutingTransferPlanId(messageId);
        setIsLoading(true);
        try {
            setMessages(prev => [...prev, {
                id: crypto.randomUUID(),
                role: 'assistant',
                content: `Executing reviewed transfer plan: ${selectedOperations.length} selected operation(s), ${plannedCalls.length} total with dependencies.`,
                timestamp: new Date(),
            }]);

            const levels = buildExecutionLevels(plannedCalls);
            await executePipeline(levels, tc => executeTool(tc, 0, undefined, { turnScope }));
        } finally {
            setExecutingTransferPlanId(null);
            // Stop or a new chat owns the shared state when the scope is no
            // longer active; clearing it here would end that turn's loading.
            if (activeTurnRef.current === turnScope) {
                activeTurnRef.current = null;
                chatRequestsRef.current.setTurn(null);
                setIsLoading(false);
            }
        }
    }, [executeTool, isLoading, leaveTurnOnScreen]);

    // PERF-02: stable callbacks for the memoized ChatMessageRow. The row's
    // comparator deliberately ignores callback identity, so these read the latest
    // hook closures via a ref to stay current without changing identity.
    const rowHandlersRef = useRef({ forkConversation, executeTransferPlan, isLoading });
    useLayoutEffect(() => { rowHandlersRef.current = { forkConversation, executeTransferPlan, isLoading }; }, [forkConversation, executeTransferPlan, isLoading]);
    const handleToggleExpand = useCallback((id: string, expand: boolean) => {
        setExpandedMessages(prev => {
            const s = new Set(prev);
            if (expand) s.add(id); else s.delete(id);
            return s;
        });
    }, [setExpandedMessages]);
    const handleCopyMessage = useCallback((m: Message) => {
        copyText(m.content.replace(/<[^>]*>/g, '')).then(() => {
            setCopiedId(m.id);
            setTimeout(() => setCopiedId(null), 1500);
        }, () => undefined);
    }, []);
    const handleForkMessage = useCallback((id: string) => {
        // The answer or the plan under way looks for its message by the id it has
        // here, and a branch gives its copies new ones.
        if (rowHandlersRef.current.isLoading) return;
        cancelActiveStream();
        setPendingToolCalls([]);
        rowHandlersRef.current.forkConversation(id);
    }, [cancelActiveStream]);
    const handleExecutePlanRow = useCallback(async (m: Message, ids: string[]) => {
        const data = m.toolResultData;
        if (isTransferPlanResultData(data)) {
            await rowHandlersRef.current.executeTransferPlan(m.id, data.plan, ids);
        }
    }, []);

    const executeToolWithHistory = async (
        tc: AgentToolCall, history: Array<Record<string, unknown>>, scope: unknown, options?: ExecuteToolOptions,
    ): Promise<ToolOutcome> => {
        if (autoStopRef.current || activeTurnRef.current !== scope) return TOOL_CANCELLED;
        if (!recordToolDispatch(toolExposureRef.current, scope, toolRegistryRef.current, tc.toolName, tc.args, executedToolSignaturesRef.current)) {
            const refused = toolFailed('tool is not loaded for this turn or its identity changed. Use tool_search first.');
            appendToolResult(history, tc.id, refused.content);
            return refused;
        }
        const outcome = await executeTool(tc, 0, undefined, { ...options, turnScope: typeof scope === 'string' ? scope : undefined });
        if (autoStopRef.current || activeTurnRef.current !== scope) return TOOL_CANCELLED;
        if (options?.rememberForSession && toolRan(outcome)) sessionApprovedToolsRef.current.add(tc.toolName);
        appendToolResult(history, tc.id, outcome.content);
        return outcome;
    };

    /** Counts one request toward the conversation and returns the tokens of its turn so far. */
    const countTurnTokens = (usageKey: string, scope: unknown, request: Message['tokenInfo']): Message['tokenInfo'] => {
        if (request) recordTokenUsage(usageKey, request.totalTokens ?? 0);
        // The late answer of a turn that was left must not start the count again.
        if (activeTurnRef.current !== scope) return request;
        const before = turnTokensRef.current.scope === scope ? turnTokensRef.current.info : undefined;
        turnTokensRef.current = { scope, info: addTokenInfo(before, request) };
        return turnTokensRef.current.info;
    };

    // Multi-step autonomous tool execution loop
    const executeMultiStep = async (
        initialToolResult: string,
        aiRequest: Record<string, unknown>,
        messageHistory: Array<Record<string, unknown>>,
        modelInfo: { modelName: string; providerName: string; providerType: AIProviderType },
        modelDef: { supportsStreaming?: boolean; supportsTools?: boolean; supportsThinking?: boolean; supportsParallelTools?: boolean; maxContextTokens?: number; maxContextTokensChosen?: boolean; providerCapabilities?: { maxContextTokens?: number } } | undefined,
    ) => {
        if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;
        // Every step counts under the chat this loop runs for, even if a reply lands after a switch.
        const usageKey = conversationUsageKey();
        let stepCount = 1;
        let lastToolResult = initialToolResult;
        let consecutiveErrors = 0;
        const MAX_CONSECUTIVE_ERRORS = 3; // A1-05: Circuit breaker for Extreme Mode
        setIsAutoExecuting(true);
        setAutoStepCount(1);

        try {
            while (stepCount < effectiveMaxSteps && !autoStopRef.current && activeTurnRef.current === aiRequest.turn_scope) {
                // Add tool result to message history for next AI call
                if (hasStructuredTurn(messageHistory)) {
                    assertToolResultsComplete(messageHistory);
                } else {
                    messageHistory.push({ role: 'assistant', content: `Tool result:\n${lastToolResult}` });
                    messageHistory.push({ role: 'user', content: 'Continue with the next step based on the tool result above. If the task is complete, respond normally without calling a tool.' });
                }

                const loadedTools = aiRequest.tools && toolExposureRef.current && toolExposureRef.current.scope === aiRequest.turn_scope
                    ? toolExposureRef.current.definitions() : aiRequest.tools;
                // Make another AI call, cancellable by Stop like the stream
                const response = await chatRequestsRef.current.call<{
                    content: string;
                    model: string;
                    tokens_used?: number;
                    input_tokens?: number;
                    output_tokens?: number;
                    cache_creation_input_tokens?: number;
                    cache_read_input_tokens?: number;
                    native_turn?: NativeTurn;
                    tool_calls?: Array<{ id: string; name: string; arguments: unknown }>;
                }>({
                    ...aiRequest, messages: messageHistory,
                    ...(loadedTools ? { tools: loadedTools } : {}),
                    // The history grew by a step, so there is less room for the reply.
                    max_tokens: fitMaxTokens(aiRequest.max_tokens as number, contextWindowForReply(modelInfo.providerType, aiRequest.model as string, modelDef?.maxContextTokens, modelDef?.providerCapabilities?.maxContextTokens, modelDef?.maxContextTokensChosen), promptChars(messageHistory, loadedTools)),
                });

                // Each step was billed whether or not the loop goes on, and a step
                // that ends in a tool call has no message: count it here, first.
                const turnTokens = countTurnTokens(usageKey, aiRequest.turn_scope, computeTokenInfo(response.input_tokens, response.output_tokens, response.tokens_used, response.cache_creation_input_tokens, response.cache_read_input_tokens));

                if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;
                if (requiresNativeTurn(aiRequest) && response.tool_calls?.length && !response.native_turn) throw new Error(t('ai.error.missingNativeToolState'));
                if (response.native_turn && !nativeTurnMatches(response.native_turn, aiRequest)) throw new Error(t('ai.error.nativeTurnScopeMismatch'));
                if (response.native_turn && response.tool_calls?.length) appendAssistantTurn(messageHistory, response.content, response.tool_calls, response.native_turn);

                // Parse ALL tool calls from response (parallel support)
                let allToolsParsedMS: Array<{ tool: string; args: Record<string, unknown>; id: string }> = [];
                if (response.tool_calls && response.tool_calls.length > 0) {
                    allToolsParsedMS = response.tool_calls.map((tc: { id: string; name: string; arguments: unknown }) => ({
                        tool: tc.name,
                        args: (() => {
                            if (typeof tc.arguments === 'string') {
                                try { return JSON.parse(tc.arguments) as Record<string, unknown>; }
                                catch { return {} as Record<string, unknown>; }
                            }
                            return tc.arguments as Record<string, unknown>;
                        })(),
                        id: tc.id || crypto.randomUUID(),
                    }));
                } else if (acceptsTextToolCalls(aiRequest, messageHistory)) {
                    const fallbacks = parseToolCalls(response.content);
                    if (fallbacks.length > 0) allToolsParsedMS = fallbacks.map(fb => ({ ...fb, id: crypto.randomUUID() }));
                }

                if (allToolsParsedMS.length === 0) {
                    // AI responded without a tool call - show final response and stop
                    const finalMsg: Message = {
                        id: crypto.randomUUID(),
                        role: 'assistant',
                        content: response.content,
                        timestamp: new Date(),
                        modelInfo,
                        tokenInfo: turnTokens,
                    };
                    setMessages(prev => [...prev, finalMsg]);
                    break;
                }

                // Duplicate tool call detection: if ALL requested tools were already
                // executed with identical args in this conversation turn, break the loop.
                // This prevents models (e.g. Llama) from repeating the same call.
                const allDuplicates = allToolsParsedMS.every(tc => {
                    const sig = `${tc.tool}::${JSON.stringify(tc.args)}`;
                    return executedToolSignaturesRef.current.has(sig);
                });
                if (allDuplicates) {
                    const finalMsg: Message = {
                        id: crypto.randomUUID(),
                        role: 'assistant',
                        content: response.content || lastToolResult,
                        // The output of the call it repeats is not an answer: like the other
                        // outputs it carries no model, which is what the history keeps of it.
                        ...(response.content ? { modelInfo } : { toolName: allToolsParsedMS[0].tool }),
                        timestamp: new Date(),
                        tokenInfo: turnTokens,
                    };
                    setMessages(prev => [...prev, finalMsg]);
                    break;
                }

                // Separate safe vs approval-required
                for (const call of allToolsParsedMS.filter(call => !isLoadedTool(call.tool))) {
                    appendToolResult(messageHistory, call.id, 'Error: tool not loaded or identity changed; call tool_search first');
                }
                const safeMS = allToolsParsedMS.filter(p => isAutoApproved(p.tool) && isLoadedTool(p.tool));
                const approvalMS = allToolsParsedMS.filter(p => !isAutoApproved(p.tool) && isLoadedTool(p.tool));

                // All safe tools: execute in parallel
                stepCount++;
                setAutoStepCount(stepCount);

                const safeToolCalls = safeMS.map(sc => ({
                    id: sc.id, toolName: sc.tool, args: sc.args, status: 'approved' as const,
                }));
                const levels = buildExecutionLevels(safeToolCalls);
                const results = await executePipeline(levels, tc => executeToolWithHistory(tc, messageHistory, aiRequest.turn_scope));
                const combinedResult = joinToolOutcomes(results)
                    || (allToolsParsedMS.some(call => !isLoadedTool(call.tool)) ? 'Error: tool not loaded or identity changed; call tool_search first' : '');

                if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;

                if (approvalMS.length > 0) {
                    // Pause multi-step for user approval
                    const pendingMsg: Message = {
                        id: crypto.randomUUID(),
                        role: 'assistant',
                        content: response.content || '',
                        timestamp: new Date(),
                        modelInfo,
                    };
                    setMessages(prev => [...prev, pendingMsg]);
                    const pending = approvalMS.map(ac => ({
                        id: ac.id, toolName: ac.tool, args: ac.args, status: 'pending' as const,
                    }));
                    // Validate tool arguments in parallel
                    const pendingWithValidation = await Promise.all(
                        pending.map(async (tc) => {
                            const validation = await validateToolArgs(tc.toolName, tc.args);
                            return { ...tc, validation };
                        })
                    );
                    if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;
                    multiStepContextRef.current = { aiRequest, messageHistory, modelInfo, modelDef };
                    setPendingToolCalls(pendingWithValidation);
                    break; // Stop auto-loop, user must approve
                }

                if (!combinedResult) break;

                // A1-05: Circuit breaker: pause after consecutive errors to prevent runaway destruction
                // A step with no result here only asked for tools that are not loaded.
                if (results.length === 0 || stepFailed(results)) {
                    consecutiveErrors++;
                    if (consecutiveErrors >= MAX_CONSECUTIVE_ERRORS) {
                        const breakerMsg: Message = {
                            id: crypto.randomUUID(),
                            role: 'assistant',
                            content: `Circuit breaker triggered: ${MAX_CONSECUTIVE_ERRORS} consecutive errors detected. Auto-execution paused for safety.`,
                            timestamp: new Date(),
                            modelInfo,
                        };
                        setMessages(prev => [...prev, breakerMsg]);
                        break;
                    }
                } else {
                    consecutiveErrors = 0;
                }

                lastToolResult = combinedResult;
            }

            if (stepCount >= effectiveMaxSteps) {
                const maxMsg: Message = {
                    id: crypto.randomUUID(),
                    role: 'assistant',
                    content: `Multi-step execution completed after ${effectiveMaxSteps} steps (maximum reached).`,
                    timestamp: new Date(),
                };
                setMessages(prev => [...prev, maxMsg]);
            }
        } catch (error: unknown) {
            if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;
            const errMsg: Message = {
                id: crypto.randomUUID(),
                role: 'assistant',
                content: `Multi-step execution error: ${String(error)}`,
                timestamp: new Date(),
            };
            setMessages(prev => [...prev, errMsg]);
        } finally {
            if (activeTurnRef.current === aiRequest.turn_scope) {
                setIsAutoExecuting(false);
                setAutoStepCount(0);
                setIsLoading(false);
                dispatchAIStatus('idle');
            }
        }
    };

    const dispatchAIStatus = (status: 'idle' | 'streaming' | 'tool-execution' | 'error') => {
        window.dispatchEvent(new CustomEvent('ai-status-changed', { detail: status }));
    };

    const delegationStatusLabel = (status: DelegationEvent['status'] | DelegationView['status']) => {
        switch (status) {
            case 'cancelling': return t('ai.workerStopping');
            case 'queued': return t('ai.workerQueued');
            case 'running': return t('ai.workerRunning');
            case 'completed': return t('ai.workerCompleted');
            case 'cancelled': return t('ai.workerCancelled');
            case 'budget_exhausted': return t('ai.workerBudgetExhausted');
            case 'failed': return t('ai.workerFailed');
        }
    };

    const handleDelegateSend = async () => {
        const goal = input.trim();
        if (!goal || !localPath || isLoading || attachedImages.length > 0) return;
        // The chat the delegation's tokens count toward, fixed when it starts.
        const usageKey = conversationUsageKey();
        const remoteProfiles = selectedRemoteWorkerIds
            .map(id => remoteWorkerProfiles.find(profile => profile.id === id))
            .filter((profile): profile is DelegatedRemoteProfile => Boolean(profile));
        leaveTurnOnScreen();
        const requestId = crypto.randomUUID();
        activeDelegationIdRef.current = requestId;
        cancelRequestedDelegationIdRef.current = null;
        setDelegationView({ requestId, root: localPath, remoteProfiles, status: 'running', events: [], workers: [] });
        // What it asks and what it answers stay in the chat, as a message does.
        turnTargetsRef.current.start(requestId);
        void accountHistory.of(messages, turnTargetsRef.current.accountOf(requestId));
        setMessages(previous => [...previous, {
            id: crypto.randomUUID(), role: 'user', content: goal, timestamp: new Date(),
        }]);
        setInput('');
        if (inputRef.current) inputRef.current.style.height = 'auto';
        setIsLoading(true);
        dispatchAIStatus('streaming');
        try {
            const settings = await secureGetWithFallback<AISettings>('ai_settings', 'aeroftp_ai_settings');
            if (!settings) throw new Error(t('ai.noModelsConfigured'));
            settings.models = reconcileProviderModels(settings.models, settings.providers);
            const activeModel = resolveRoutedModels(selectedModel, settings, goal).primary;
            if (!activeModel) throw new Error(t('ai.noModelsConfigured'));
            if (activeDelegationIdRef.current !== requestId) return;
            const provider = settings.providers.find(item => item.id === activeModel.providerId);
            if (!provider) throw new Error(t('ai.noModelsConfigured'));
            const result = await invoke<DelegationResult>('ai_delegate_local', {
                requestId,
                providerId: activeModel.providerId,
                modelName: activeModel.modelName,
                root: localPath,
                goal,
                remoteProfiles: remoteProfiles.map(profile => ({ profileId: profile.id, root: profile.root })),
            });
            // The parent and its workers used these tokens even if the view
            // was cancelled meanwhile: count them before any check below.
            const tokenInfo = computeTokenInfo(result.inputTokens, result.outputTokens, undefined);
            recordTokenUsage(usageKey, tokenInfo?.totalTokens ?? 0);
            if (activeDelegationIdRef.current !== requestId) return;
            if (cancelRequestedDelegationIdRef.current === requestId) {
                setDelegationView(previous => previous?.requestId === requestId
                    ? { ...previous, status: 'cancelled' } : previous);
                return;
            }
            setDelegationView(previous => previous?.requestId === requestId
                ? { ...previous, status: 'completed', workers: result.workers } : previous);
            setMessages(previous => [...previous, {
                id: crypto.randomUUID(), role: 'assistant', content: result.answer, timestamp: new Date(),
                modelInfo: {
                    modelName: activeModel.displayName,
                    providerName: activeModel.providerName,
                    providerType: activeModel.providerType,
                },
                tokenInfo,
            }]);
        } catch (error) {
            if (activeDelegationIdRef.current !== requestId) return;
            if (cancelRequestedDelegationIdRef.current === requestId) {
                setDelegationView(previous => previous?.requestId === requestId
                    ? { ...previous, status: 'cancelled' } : previous);
                return;
            }
            setDelegationView(previous => previous?.requestId === requestId
                ? { ...previous, status: 'failed' } : previous);
            setMessages(previous => [...previous, {
                id: crypto.randomUUID(), role: 'assistant',
                content: `${t('ai.workerFailed')}: ${String(error)}`, timestamp: new Date(),
            }]);
            dispatchAIStatus('error');
        } finally {
            if (activeDelegationIdRef.current === requestId) {
                activeDelegationIdRef.current = null;
                cancelRequestedDelegationIdRef.current = null;
                setIsLoading(false);
                dispatchAIStatus('idle');
            }
        }
    };

    useEffect(() => {
        if (!localPath) setDelegateLocal(false);
    }, [localPath]);

    useEffect(() => {
        if (!delegateLocal) {
            setSelectedRemoteWorkerIds([]);
            return;
        }
        let current = true;
        void loadSavedServerProfiles().then(profiles => {
            if (!current) return;
            const eligible = profiles.filter(profile => profile.protocol === 's3'
                && !profile.aeroCryptOverlay && !profile.password).map(profile => ({
                id: profile.id,
                name: profile.name,
                root: profile.initialPath
                    ? `/${profile.initialPath.replace(/^\/+|\/+$/g, '')}` : '/',
            })).filter(profile => profile.id && profile.root.split('/').every(part => part !== '.' && part !== '..'));
            setRemoteWorkerProfiles(eligible);
            setSelectedRemoteWorkerIds(previous => previous.filter(id => eligible.some(profile => profile.id === id)));
        }).catch(() => { if (current) setRemoteWorkerProfiles([]); });
        return () => { current = false; };
    }, [delegateLocal]);

    const handleSend = async () => {
        if ((!input.trim() && attachedImages.length === 0) || isLoading) return;
        // The chat this turn's tokens count toward, fixed when it starts.
        const usageKey = conversationUsageKey();

        autoStopRef.current = false;
        const turnScope = crypto.randomUUID();
        activeTurnRef.current = turnScope;
        // M9: the tools of this turn are sent with its id, so Stop can reach
        // the one running and refuse the ones not started.
        chatRequestsRef.current.setTurn(turnScope);
        turnTargetsRef.current.start(turnScope);
        // Before anything can fail or be stopped: the message stays in the chat.
        const ownHistory = accountHistory.of(messages, turnTargetsRef.current.accountOf(turnScope));
        toolExposureRef.current = new ToolExposure(turnScope, toolRegistryRef.current);
        multiStepContextRef.current = null;
        setPendingToolCalls([]);

        // Clear duplicate detection for new conversation turn
        executedToolSignaturesRef.current.clear();

        // Capture attached images before clearing
        const messageImages = attachedImages.length > 0 ? [...attachedImages] : undefined;

        const userMessage: Message = {
            id: crypto.randomUUID(),
            role: 'user',
            content: input || (messageImages ? t('ai.analyzeThisImage') : ''),
            timestamp: new Date(),
            images: messageImages,
        };

        setMessages(prev => [...prev, userMessage]);
        setInput('');
        if (inputRef.current) inputRef.current.style.height = 'auto';
        clearImages();
        setIsLoading(true);
        dispatchAIStatus('streaming');

        let streamingMsgId: string | null = null;
        // True once the primary model has streamed a visible token: after that a
        // silent switch to the fallback model would rewrite an answer in progress.
        let streamProduced = false;
        try {
            // Load settings from vault (with localStorage fallback)
            const settings = await secureGetWithFallback<AISettings>('ai_settings', 'aeroftp_ai_settings');
            if (!settings) {
                throw new Error('No AI providers configured. Click ⚙️ to add one.');
            }
            // Read before the models are completed: what is filled in there was not set by the user.
            const savedMaxTokens = new Map((settings.models ?? []).map(({ id, maxTokens, maxTokensChosen }) => [id, { saved: maxTokens, chosen: maxTokensChosen }]));
            settings.models = reconcileProviderModels(settings.models, settings.providers);
            setCachedAiSettings(settings);

            // Auto-routing: classify the prompt, then resolve the model that answers
            // it plus the rule's fallback. An explicit pick in the chat header wins
            // and carries no fallback, see resolveRoutedModels.
            const routed = resolveRoutedModels(selectedModel, settings, input);
            if (!routed.primary) {
                throw new Error('No model selected. Click ⚙️ to configure a provider.');
            }

            // The window can show a connection, and a file open in the editor,
            // of the account that was in use before this one: the model is
            // told only what belongs to the account sending the message.
            const open = await turnTargetsRef.current.ownerOf(turnScope);
            // The connection can be new and the page still on the one before.
            const owner = open !== undefined && open === connectionOwner ? open : undefined;
            const shown = owner === undefined ? {} : { providerType, isConnected, serverHost, serverPort, serverUser, selectedFiles };
            const shownRemotePath = owner === undefined ? undefined : remotePath;
            const shownPanel = activeFilePanel === 'remote' && owner === undefined ? undefined : activeFilePanel;
            const editorShown = !editorFileIsRemote || (owner !== undefined && editorFileOwner === owner);

            const ownMessages = await ownHistory;

            const attemptSend = async (activeModel: SelectedModel, fallbackFrom?: string): Promise<void> => {
                const provider = settings.providers.find(p => p.id === activeModel.providerId);
                if (!provider) {
                    throw new Error(`Provider not configured for ${activeModel.providerName}`);
                }

                // Fetch API key from OS Keyring (Ollama doesn't need one)
                let apiKey: string;
                if (provider.type === 'ollama') {
                    apiKey = 'ollama';
                } else {
                    try {
                        apiKey = await invoke<string>('get_credential', { account: `ai_apikey_${provider.id}` });
                    } catch {
                        throw new Error(`API key not configured for ${activeModel.providerName}. Open AI Settings to add one.`);
                    }
                }

                // Check model capabilities (needed for context budget calculation)
                const modelDef = (() => {
                    const found = settings.models?.find((m: { id: string }) => m.id === activeModel.modelId);
                    return found ? resolveProviderModel(found, provider) : found;
                })();
                // Output limits are not context windows. Unknown models receive a
                // deliberately conservative context budget until the registry or
                // the user provides an explicit context window.
                const modelContextWindow = resolveModelContext(modelDef).tokens;

                // Phase 3: Determine budget mode and build smart context (#70, #71)
                const budgetMode = determineBudgetMode(modelContextWindow);
                const taskType = detectTaskType(userMessage.content);
                const relevantAgentMemory = await searchMemory(userMessage.content, 5);
                const workspaceCtx = await buildCodingWorkspaceContext({
                    projectPath: localPath || shownRemotePath,
                    localPath,
                    remotePath: shownRemotePath,
                    projectContext: projectContextRef.current,
                    gitBranch: gitBranchRef.current,
                    gitSummary: gitSummaryRef.current,
                    fileImports: editorShown ? fileImportsRef.current : [],
                    ragIndex: ragIndexRef.current,
                    userPrompt: userMessage.content,
                });

                // Build smart context with priority-based allocation
                const contextTokenBudget = Math.floor(modelContextWindow * 0.15); // 15% for smart context
                const smartCtx = buildSmartContextForWorkspace(workspaceCtx, {
                    userPrompt: userMessage.content,
                    taskType,
                    agentMemory: relevantAgentMemory || agentMemory,
                    tokenBudget: contextTokenBudget,
                    budgetMode,
                });
                const smartContextBlock = formatSmartContextForPrompt(smartCtx);
                const codingPlanBlock = buildCodingPlanPromptBlock(workspaceCtx, {
                    userPrompt: userMessage.content,
                    taskType,
                    agentMode,
                });
                const promptProfile = resolveAgentPromptProfile(workspaceCtx, {
                    userPrompt: userMessage.content,
                    taskType,
                });

                // Build context-aware system prompt with Phase 3 data
                const contextBlock = buildContextBlock({
                    ...shown, isCloudConnection,
                    connectionWithheld: isConnected && owner === undefined,
                    activeFilePanel: shownPanel,
                    ...(editorShown ? { editorFileName, editorFilePath } : {}),
                    ragIndex: ragIndexRef.current,
                    macros: [], // Deferred macro schemas are returned by tool_search.
                    agentMemory: relevantAgentMemory || agentMemory,
                    codingPlanBlock: codingPlanBlock || undefined,
                    smartContextBlock: smartContextBlock || undefined,
                    ...workspaceToSystemPromptContext(workspaceCtx),
                });
                const exposure = toolExposureRef.current;
                if (!exposure || exposure.scope !== turnScope) return;
                const systemPrompt = buildSystemPrompt(settings, contextBlock, activeModel.providerType, budgetMode, activeModel.modelName, {
                    selectedTools: exposure.tools(),
                    promptProfile,
                }) + '\n\n' + TOOL_EXPOSURE_GUIDE + (ownMessages.length > 0 ? '\n\n' + EARLIER_TURNS_GUIDE : '');

                // Build message history (images only on the current user message)
                const currentUserMsg: Record<string, unknown> = {
                    role: 'user',
                    content: userMessage.content,
                };
                if (messageImages && messageImages.length > 0) {
                    currentUserMsg.images = messageImages.map(img => ({
                        data: img.data,
                        media_type: img.mediaType,
                    }));
                }

                // Build context-aware message window based on model's context window
                const contextBudget = Math.floor(modelContextWindow * 0.7); // 70% for context
                const systemTokens = estimateTokens(systemPrompt);
                const currentMsgTokens = estimateTokens(userMessage.content);
                const { messages: windowMessages, historyTokens } = buildMessageWindow(
                    ownMessages, systemTokens, currentMsgTokens, contextBudget, smartCtx.totalEstimatedTokens,
                );

                // Phase 3: Update token budget indicator (#71)
                const budgetData: TokenBudgetData = {
                    modelMaxTokens: modelContextWindow,
                    systemPromptTokens: systemTokens,
                    contextTokens: smartCtx.totalEstimatedTokens,
                    historyTokens: historyTokens || 0,
                    currentMessageTokens: currentMsgTokens,
                    responseBuffer: Math.min(2048, Math.floor(modelContextWindow * 0.15)),
                };
                setTokenBudgetData(budgetData);

                const messageHistory = [
                    { role: 'system', content: systemPrompt },
                    ...windowMessages,
                    currentUserMsg,
                ];

                // Rate limit check
                const rateCheck = checkRateLimit(provider.id);
                if (!rateCheck.allowed) {
                    throw new Error(`Rate limit reached for ${activeModel.providerName}. Try again in ${rateCheck.waitSeconds}s.`);
                }
                recordRequest(provider.id);

                const useNativeTools = modelDef?.supportsTools === true;
                const useStreaming = modelDef?.supportsStreaming === true;

                // Warn user if tools are disabled on current model
                if (!useNativeTools) {
                    console.warn('[AeroAgent] Tools disabled for model:', activeModel.modelName, '- file operations will not work. Enable "Tools" in AI Settings > Models.');
                }

                // Prepare model info for message signature
                const modelInfo = {
                    modelName: activeModel.displayName,
                    providerName: activeModel.providerName,
                    providerType: activeModel.providerType,
                    ...(fallbackFrom ? { fallbackFrom } : {}),
                };

                // Build thinking budget if model supports it
                const thinkingBudget = modelDef?.supportsThinking
                    ? (settings.advancedSettings?.thinkingBudget ?? 0)
                    : undefined;

                const useOpenAIResponses = shouldUseOpenAIResponses(
                    activeModel.providerType,
                    modelDef,
                    settings.advancedSettings?.openAIResponsesEnabled ?? true,
                    provider.baseUrl,
                );

                // Resolve task-specific parameter preset (provider + detected task type)
                const preset = getParameterPreset(activeModel.providerType, taskType);

                const aiRequest = {
                    turn_scope: turnScope,
                    provider_type: activeModel.providerType,
                    model: activeModel.modelName,
                    api_key: apiKey,
                    base_url: provider.baseUrl,
                    messages: messageHistory,
                    max_tokens: fitMaxTokens(resolveMaxTokens({
                        providerType: activeModel.providerType,
                        baseUrl: provider.baseUrl,
                        model: activeModel.modelName,
                        ...savedMaxTokens.get(activeModel.modelId),
                        ceiling: modelDef?.providerCapabilities?.maxTokens,
                        general: settings.advancedSettings?.maxTokens,
                        generalChosen: settings.advancedSettings?.maxTokensChosen,
                        preset: preset.maxTokens,
                    }), contextWindowForReply(activeModel.providerType, activeModel.modelName, modelDef?.maxContextTokens, modelDef?.providerCapabilities?.maxContextTokens, modelDef?.maxContextTokensChosen), promptChars(messageHistory, useNativeTools ? exposure.definitions() : [])),
                    temperature: settings.advancedSettings?.temperature ?? preset.temperature,
                    ...(() => { const rawTopP = settings.advancedSettings?.topP ?? preset.topP; return rawTopP != null ? { top_p: Math.max(0, Math.min(1, rawTopP)) } : {}; })(),
                    ...(() => { const rawTopK = settings.advancedSettings?.topK ?? preset.topK; return rawTopK != null ? { top_k: Math.max(1, Math.min(500, Math.round(rawTopK))) } : {}; })(),
                    ...(useNativeTools ? { tools: exposure.definitions() } : {}),
                    ...(thinkingBudget !== undefined ? { thinking_budget: thinkingBudget } : {}),
                    ...(settings.advancedSettings?.webSearchEnabled ? { web_search: true } : {}),
                    ...(useOpenAIResponses ? { use_responses_api: true } : {}),
                };

                if (autoStopRef.current || activeTurnRef.current !== turnScope) return;
                const webSearchActive = !!settings.advancedSettings?.webSearchEnabled;

                if (useStreaming) {
                    // Streaming mode: incremental rendering
                    const streamId = `stream_${crypto.randomUUID()}`;
                    const msgId = crypto.randomUUID();
                    streamingMsgId = msgId;
                    streamingMsgIdRef.current = msgId;
                    activeStreamIdRef.current = streamId;
                    let streamContent = '';
                    // The stream command reports provider failures through its own
                    // catch rather than by rejecting this scope, so the error is
                    // captured here and rethrown below once it is clear that nothing
                    // reached the user. Without this, a streaming failure could never
                    // reach the routing fallback.
                    let streamError: unknown = null;
                    type ToolCallEntry = { id: string; name: string; arguments: unknown };
                    const streamResult: {
                        nativeTurn?: NativeTurn;
                        toolCalls: ToolCallEntry[] | null;
                        inputTokens: number | undefined;
                        outputTokens: number | undefined;
                        cacheCreationTokens: number | undefined;
                        cacheReadTokens: number | undefined;
                    } = { toolCalls: null, inputTokens: undefined, outputTokens: undefined, cacheCreationTokens: undefined, cacheReadTokens: undefined };

                    // Add placeholder message
                    const streamMsg: Message = {
                        id: msgId,
                        role: 'assistant',
                        content: '',
                        timestamp: new Date(),
                        modelInfo,
                        ...(webSearchActive ? { webSearchUsed: true } : {}),
                    };
                    setMessages(prev => [...prev, streamMsg]);

                    // Extended thinking state
                    let thinkingContent = '';
                    let thinkingStartTime = 0;
                    let thinkingEnded = false;
                    // Not every provider says when the thinking ends: the answer, or
                    // the end of the stream, ends it as well.
                    const endThinking = () => {
                        if (thinkingStartTime === 0 || thinkingEnded) return;
                        thinkingEnded = true;
                        const duration = Math.round((Date.now() - thinkingStartTime) / 1000);
                        setMessages(prev => prev.map(m =>
                            m.id === msgId ? { ...m, thinking: thinkingContent, thinkingDuration: duration } : m
                        ));
                    };

                    // Promise to track stream completion (fix H-003: unlisten race)
                    let resolveStream: () => void;
                    const streamDone = new Promise<void>(resolve => { resolveStream = resolve; });
                    const timeoutSecs = streamTimeoutSecs(settings.advancedSettings?.streamingTimeoutSecs, aiRequest.provider_type);
                    const watch = watchSilence(timeoutSecs);

                    // The backend tells of a failure twice, with the last chunk and by
                    // rejecting the command, in either order: the first one is shown,
                    // under the text that had arrived.
                    const failStream = (rawErr: string, error: unknown = rawErr) => {
                        if (streamError === null) {
                            streamError = error;
                            streamContent = failedReply(streamContent, rawErr, t);
                            setMessages(prev => prev.map(m =>
                                m.id === msgId ? { ...m, content: streamContent } : m
                            ));
                        }
                        resolveStream();
                    };

                    // Listen for stream chunks (with thinking + tool calls support).
                    // createTauriListener returns a synchronous disposer and internally
                    // guards the late-resolution race: if the component unmounts or
                    // cancelActiveStream runs before the underlying `listen()` resolves,
                    // the eventual UnlistenFn is called immediately on arrival instead
                    // of being orphaned.
                    const unlisten = createTauriListener<{
                        content: string;
                        done: boolean;
                        native_turn?: NativeTurn;
                        tool_calls?: Array<{ id: string; name: string; arguments: unknown }>;
                        input_tokens?: number;
                        output_tokens?: number;
                        cache_creation_input_tokens?: number;
                        cache_read_input_tokens?: number;
                        thinking?: string;
                        thinking_done?: boolean;
                    }>(`ai-stream-${streamId}`, (event) => {
                        if (autoStopRef.current || activeTurnRef.current !== turnScope) return;
                        watch.heard();
                        const chunk = event.payload;

                        // Handle thinking blocks (Claude extended thinking)
                        if (chunk.thinking) {
                            if (thinkingStartTime === 0) thinkingStartTime = Date.now();
                            thinkingEnded = false;
                            thinkingContent += chunk.thinking;
                            setMessages(prev => prev.map(m =>
                                m.id === msgId ? { ...m, thinking: thinkingContent } : m
                            ));
                        }
                        if (chunk.thinking_done || chunk.content || chunk.done) endThinking();

                        const failure = streamFailure(chunk);
                        if (failure !== null) {
                            failStream(failure);
                            return;
                        }

                        // Handle content
                        if (chunk.content) {
                            streamProduced = true;
                            streamContent += chunk.content;
                            setMessages(prev => prev.map(m =>
                                m.id === msgId ? { ...m, content: streamContent } : m
                            ));
                        }
                        if (chunk.done) {
                            if (chunk.native_turn) streamResult.nativeTurn = chunk.native_turn;
                            if (chunk.tool_calls) streamResult.toolCalls = chunk.tool_calls;
                            if (chunk.input_tokens) streamResult.inputTokens = chunk.input_tokens;
                            if (chunk.output_tokens) streamResult.outputTokens = chunk.output_tokens;
                            if (chunk.cache_creation_input_tokens) streamResult.cacheCreationTokens = chunk.cache_creation_input_tokens;
                            if (chunk.cache_read_input_tokens) streamResult.cacheReadTokens = chunk.cache_read_input_tokens;
                            resolveStream();
                        }
                    });

                    // Store unlisten ref for cancellation on conversation switch
                    streamUnlistenRef.current = () => { unlisten(); resolveStream(); };

                    // Fire the stream command (don't await its completion for unlisten)
                    invoke('ai_chat_stream', { request: aiRequest, streamId }).catch((err: unknown) => {
                        if (autoStopRef.current || activeTurnRef.current !== turnScope) { resolveStream(); return; }
                        failStream(err instanceof Error ? err.message : String(err), err);
                    });

                    // Wait for the done event, or for a silence that is too long, then unlisten.
                    try {
                        await Promise.race([streamDone, watch.silence]);
                    } catch (timeoutErr) {
                        // Timeout occurred - add error message and clean up
                        if (!streamProduced) streamError = timeoutErr;
                        // Stop the backend task for this stream before anything
                        // else starts one. Giving up on the listener does not stop
                        // the provider: the primary would keep streaming, and
                        // billing, while the fallback request runs beside it.
                        invoke('ai_cancel_stream', { streamId }).catch(() => {});
                        streamContent += `\n\n[Stream timeout - no response received for ${Math.round(timeoutSecs)} seconds]`;
                        setMessages(prev => prev.map(m =>
                            m.id === msgId ? { ...m, content: streamContent } : m
                        ));
                    } finally {
                        watch.stop();
                    }
                    // A stop, an error or a timeout ends it without a last chunk.
                    endThinking();
                    unlisten();
                    if (activeStreamIdRef.current === streamId) {
                        streamUnlistenRef.current = null;
                        activeStreamIdRef.current = null;
                    }

                    // Nothing was rendered and the stream failed: surface it as a real
                    // rejection so the caller can fall back. When tokens did arrive the
                    // partial answer stays on screen exactly as before.
                    if (streamError !== null && !streamProduced) {
                        throw streamError;
                    }

                    // The provider has billed these tokens whether or not the turn
                    // goes on, so record them before any early return.
                    // Every request counts toward the conversation's tokens, tool-loop steps included.
                    const tokenInfo = countTurnTokens(usageKey, turnScope, computeTokenInfo(streamResult.inputTokens, streamResult.outputTokens, undefined, streamResult.cacheCreationTokens, streamResult.cacheReadTokens));

                    if (autoStopRef.current || activeTurnRef.current !== turnScope) return;
                    if (streamError !== null || (requiresNativeTurn(aiRequest) && !streamResult.nativeTurn)) {
                        // An incomplete native answer (length, timeout) still shows what it used.
                        if (streamError === null && tokenInfo) {
                            setMessages(prev => prev.map(m => m.id === msgId ? { ...m, tokenInfo } : m));
                        }
                        return;
                    }
                    if (streamResult.nativeTurn && !nativeTurnMatches(streamResult.nativeTurn, aiRequest)) throw new Error(t('ai.error.nativeTurnScopeMismatch'));
                    if (streamResult.nativeTurn && streamResult.toolCalls?.length) appendAssistantTurn(messageHistory, streamContent, streamResult.toolCalls, streamResult.nativeTurn);

                    // Check for tool calls from streaming: process ALL (parallel support)
                    let allToolsParsed: Array<{ tool: string; args: Record<string, unknown>; id: string }> = [];
                    if (streamResult.toolCalls && streamResult.toolCalls.length > 0) {
                        allToolsParsed = streamResult.toolCalls.map(tc => ({
                            tool: tc.name,
                            args: (() => {
                                if (typeof tc.arguments === 'string') {
                                    try { return JSON.parse(tc.arguments as string) as Record<string, unknown>; }
                                    catch { return {} as Record<string, unknown>; }
                                }
                                return tc.arguments as Record<string, unknown>;
                            })(),
                            id: tc.id || crypto.randomUUID(),
                        }));
                    } else if (acceptsTextToolCalls(aiRequest, messageHistory)) {
                        const fallbacks = parseToolCalls(streamContent);
                        if (fallbacks.length > 0) allToolsParsed = fallbacks.map(fb => ({ ...fb, id: crypto.randomUUID() }));
                    }

                    if (allToolsParsed.length > 0) {
                        // Separate safe (auto-execute) vs approval-required tools
                        for (const call of allToolsParsed.filter(call => !isLoadedTool(call.tool))) {
                            appendToolResult(messageHistory, call.id, 'Error: tool not loaded or identity changed; call tool_search first');
                        }
                        const safeCalls = allToolsParsed.filter(p => isAutoApproved(p.tool) && isLoadedTool(p.tool));
                        const approvalCalls = allToolsParsed.filter(p => !isAutoApproved(p.tool) && isLoadedTool(p.tool));

                        // Execute safe tools in parallel
                        if (safeCalls.length > 0) {
                            const safeToolCalls = safeCalls.map(sc => ({
                                id: sc.id,
                                toolName: sc.tool,
                                args: sc.args,
                                status: 'approved' as const,
                            }));
                            const levels = buildExecutionLevels(safeToolCalls);
                            const results = await executePipeline(levels, tc => executeToolWithHistory(tc, messageHistory, aiRequest.turn_scope));
                            const combinedResult = joinToolOutcomes(results);
                            if (combinedResult && !autoStopRef.current && approvalCalls.length === 0) {
                                await executeMultiStep(combinedResult, aiRequest, [...messageHistory], modelInfo, modelDef);
                                return;
                            }
                        }

                        if (safeCalls.length === 0 && approvalCalls.length === 0 && !autoStopRef.current) {
                            await executeMultiStep('Error: tool not loaded or identity changed; call tool_search first', aiRequest, messageHistory, modelInfo, modelDef);
                            return;
                        }

                        // Queue approval-required tools
                        if (approvalCalls.length > 0) {
                            setMessages(prev => prev.map(m =>
                                m.id === msgId ? { ...m, content: streamContent || '' } : m
                            ));
                            const pending = approvalCalls.map(ac => ({
                                id: ac.id,
                                toolName: ac.tool,
                                args: ac.args,
                                status: 'pending' as const,
                            }));
                            // Validate tool arguments in parallel
                            const pendingWithValidation = await Promise.all(
                                pending.map(async (tc) => {
                                    const validation = await validateToolArgs(tc.toolName, tc.args);
                                    return { ...tc, validation };
                                })
                            );
                            if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;
                            multiStepContextRef.current = { aiRequest, messageHistory, modelInfo, modelDef };
                            setPendingToolCalls(pendingWithValidation);
                        }
                    } else {
                        // Update final message with token info
                        setMessages(prev => prev.map(m =>
                            m.id === msgId ? { ...m, content: streamContent, tokenInfo } : m
                        ));
                    }
                } else {
                    // Non-streaming mode: single response
                    const response = await withRetry(() =>
                        chatRequestsRef.current.call<{
                            content: string;
                            model: string;
                            tokens_used?: number;
                            input_tokens?: number;
                            output_tokens?: number;
                            cache_creation_input_tokens?: number;
                            cache_read_input_tokens?: number;
                            finish_reason?: string;
                            native_turn?: NativeTurn;
                            tool_calls?: Array<{ id: string; name: string; arguments: unknown }>;
                        }>(aiRequest)
                    );

                    // Billed tokens are recorded before any check that can end the turn.
                    // Every request counts toward the conversation's tokens (non-streaming path).
                    const tokenInfo = countTurnTokens(usageKey, turnScope, computeTokenInfo(response.input_tokens, response.output_tokens, response.tokens_used, response.cache_creation_input_tokens, response.cache_read_input_tokens));

                    if (autoStopRef.current || activeTurnRef.current !== turnScope) return;
                    if (requiresNativeTurn(aiRequest) && response.tool_calls?.length && !response.native_turn) throw new Error(t('ai.error.missingNativeToolState'));
                    if (response.native_turn && !nativeTurnMatches(response.native_turn, aiRequest)) throw new Error(t('ai.error.nativeTurnScopeMismatch'));
                    if (response.native_turn && response.tool_calls?.length) appendAssistantTurn(messageHistory, response.content, response.tool_calls, response.native_turn);

                    // Check if AI wants to use tools: process ALL (parallel support)
                    let allToolsParsedNS: Array<{ tool: string; args: Record<string, unknown>; id: string }> = [];
                    if (response.tool_calls && response.tool_calls.length > 0) {
                        allToolsParsedNS = response.tool_calls.map((tc: { id: string; name: string; arguments: unknown }) => ({
                            tool: tc.name,
                            args: (() => {
                                if (typeof tc.arguments === 'string') {
                                    try { return JSON.parse(tc.arguments) as Record<string, unknown>; }
                                    catch { return {} as Record<string, unknown>; }
                                }
                                return tc.arguments as Record<string, unknown>;
                            })(),
                            id: tc.id || crypto.randomUUID(),
                        }));
                    } else if (acceptsTextToolCalls(aiRequest, messageHistory)) {
                        const fallbacks = parseToolCalls(response.content);
                        if (fallbacks.length > 0) allToolsParsedNS = fallbacks.map(fb => ({ ...fb, id: crypto.randomUUID() }));
                    }

                    if (allToolsParsedNS.length > 0) {
                        for (const call of allToolsParsedNS.filter(call => !isLoadedTool(call.tool))) {
                            appendToolResult(messageHistory, call.id, 'Error: tool not loaded or identity changed; call tool_search first');
                        }
                        const safeCalls = allToolsParsedNS.filter(p => isAutoApproved(p.tool) && isLoadedTool(p.tool));
                        const approvalCalls = allToolsParsedNS.filter(p => !isAutoApproved(p.tool) && isLoadedTool(p.tool));

                        if (safeCalls.length > 0) {
                            const safeToolCalls = safeCalls.map(sc => ({
                                id: sc.id, toolName: sc.tool, args: sc.args, status: 'approved' as const,
                            }));
                            const levels = buildExecutionLevels(safeToolCalls);
                            const results = await executePipeline(levels, tc => executeToolWithHistory(tc, messageHistory, aiRequest.turn_scope));
                            const combinedResult = joinToolOutcomes(results);
                            if (combinedResult && !autoStopRef.current && approvalCalls.length === 0) {
                                await executeMultiStep(combinedResult, aiRequest, [...messageHistory], modelInfo, modelDef);
                                return;
                            }
                        }

                        if (safeCalls.length === 0 && approvalCalls.length === 0 && !autoStopRef.current) {
                            await executeMultiStep('Error: tool not loaded or identity changed; call tool_search first', aiRequest, messageHistory, modelInfo, modelDef);
                            return;
                        }

                        if (approvalCalls.length > 0) {
                            const pendingMessage: Message = {
                                id: crypto.randomUUID(),
                                role: 'assistant',
                                content: response.content || '',
                                timestamp: new Date(),
                                modelInfo,
                            };
                            setMessages(prev => [...prev, pendingMessage]);
                            const pending = approvalCalls.map(ac => ({
                                id: ac.id, toolName: ac.tool, args: ac.args, status: 'pending' as const,
                            }));
                            // Validate tool arguments in parallel
                            const pendingWithValidation = await Promise.all(
                                pending.map(async (tc) => {
                                    const validation = await validateToolArgs(tc.toolName, tc.args);
                                    return { ...tc, validation };
                                })
                            );
                            if (autoStopRef.current || activeTurnRef.current !== aiRequest.turn_scope) return;
                            multiStepContextRef.current = { aiRequest, messageHistory, modelInfo, modelDef };
                            setPendingToolCalls(pendingWithValidation);
                        }
                    } else {
                        const assistantMessage: Message = {
                            id: crypto.randomUUID(),
                            role: 'assistant',
                            content: response.content,
                            timestamp: new Date(),
                            modelInfo,
                            tokenInfo,
                            ...(webSearchActive ? { webSearchUsed: true } : {}),
                        };
                        setMessages(prev => [...prev, assistantMessage]);
                    }
                }
            };

            try {
                await attemptSend(routed.primary);
            } catch (primaryError) {
                // Fail over only when a second endpoint could plausibly do better and
                // nothing has been shown to the user yet. Once a token has streamed,
                // swapping models mid-answer would replace a partial reply with a
                // different voice, which is worse than surfacing the error.
                if (autoStopRef.current || activeTurnRef.current !== turnScope) return;
                if (!routed.fallback || streamProduced || !isFailoverWorthy(primaryError)) {
                    throw primaryError;
                }
                if (streamingMsgId) {
                    const failedPlaceholderId = streamingMsgId;
                    setMessages(prev => prev.filter(m => m.id !== failedPlaceholderId));
                    streamingMsgId = null;
                    streamingMsgIdRef.current = null;
                }
                logger.debug('[AeroAgent] Routing fallback:', routed.primary.displayName, '->', routed.fallback.displayName, String(primaryError));
                await attemptSend(routed.fallback, routed.primary.displayName);
            }

        } catch (error: unknown) {
            if (autoStopRef.current || activeTurnRef.current !== turnScope) return;
            const rawErr = String(error);
            const errorContent = formatProviderError(rawErr, t);
            if (streamingMsgId) {
                // Update the existing placeholder message instead of adding a duplicate
                setMessages(prev => prev.map(m =>
                    m.id === streamingMsgId ? { ...m, content: errorContent } : m
                ));
            } else {
                const errorMessage: Message = {
                    id: crypto.randomUUID(),
                    role: 'assistant',
                    content: errorContent,
                    timestamp: new Date(),
                };
                setMessages(prev => [...prev, errorMessage]);
            }
        } finally {
            if (activeTurnRef.current === turnScope) {
                setIsLoading(false);
                streamingMsgIdRef.current = null;
                dispatchAIStatus('idle');
            }
        }
    };

    // The conversation's token count: refreshed on every recorded request
    // (a cancelled delegation adds no message) and when the conversation
    // changes; a chat not saved yet shows its tokens too.
    useEffect(() => {
        const refresh = () => setConversationTokens(conversationTokenUsage(conversationUsageKey())?.tokens ?? null);
        refresh();
        return subscribeTokenUsage(refresh);
    }, [activeConversationId, conversationUsageKey]);

    return (
        <div
            className={`flex flex-col h-full ${ct.bg} ${className} relative`}
            onDragOver={(e) => { e.preventDefault(); setIsDragOver(true); }}
            onDragLeave={(e) => { if (e.currentTarget === e.target || !e.currentTarget.contains(e.relatedTarget as Node)) setIsDragOver(false); }}
            onDrop={(e) => {
                e.preventDefault();
                setIsDragOver(false);
                const filePath = e.dataTransfer.getData('text/plain');
                if (filePath && filePath.startsWith('/')) {
                    setInput(`Analyze file: \`${filePath}\`\n\n`);
                    setTimeout(() => inputRef.current?.focus(), 100);
                }
            }}
        >
            {/* Drag & Drop overlay */}
            {isDragOver && (
                <div className="absolute inset-0 z-50 flex items-center justify-center bg-purple-500/10 backdrop-blur-sm border-2 border-dashed border-purple-400 rounded-lg pointer-events-none">
                    <div className="flex flex-col items-center gap-2 text-purple-500">
                        <Upload size={32} />
                        <span className="text-sm font-medium">{t('ai.dropFileToAnalyze')}</span>
                    </div>
                </div>
            )}
            <AIChatHeader
                showHistory={showHistory}
                onToggleHistory={() => setShowHistory(!showHistory)}
                onNewChat={startNewChat}
                showExportMenu={showExportMenu}
                onToggleExportMenu={() => setShowExportMenu(!showExportMenu)}
                onExport={exportConversation}
                onOpenSettings={() => setShowSettings(true)}
                onOpenHistoryManager={() => setShowHistoryManager(true)}
                hasMessages={messages.length > 0}
                appTheme={appTheme}
                agentMode={agentMode}
                onSetAgentMode={(mode) => {
                    setAgentMode(mode);
                    localStorage.setItem('aeroftp_ai_agent_mode', mode);
                    if (mode === 'extreme') setShowExtremeWarning(true);
                }}
                onExtremeWarning={() => setShowExtremeWarning(true)}
            />

            {/* Phase 3: Branch selector (#69) */}
            {(() => {
                const activeConv = conversations.find(c => c.id === activeConversationId);
                const branches = activeConv?.branches || [];
                if (branches.length === 0) return null;
                return (
                    <div className={`px-3 py-1 border-b ${ct.border} ${ct.bgSecondaryHalf}`}>
                        <BranchSelector
                            branches={branches.map(b => ({
                                id: b.id,
                                name: b.name,
                                createdAt: b.createdAt,
                            }))}
                            activeBranchId={activeBranchId}
                            onSwitchBranch={(id) => { cancelActiveStream(); setPendingToolCalls([]); switchBranch(id); }}
                            onDeleteBranch={(id) => { cancelActiveStream(); setPendingToolCalls([]); deleteBranch(id); }}
                        />
                    </div>
                );
            })()}

            <div className="flex flex-1 overflow-hidden">
            {/* History Sidebar */}
            {showHistory && (
                <div className={`w-48 flex-shrink-0 border-r ${ct.sidebarBg} flex flex-col overflow-hidden`}>
                    <div className={`p-2 text-[10px] ${ct.textMuted} uppercase tracking-wider font-medium`}>
                        {t('ai.history.titleCount', { count: conversations.length })}
                    </div>
                    <div className="flex-1 overflow-y-auto">
                        {conversations.map(conv => (
                            <div
                                key={conv.id}
                                className={`group flex items-center gap-1.5 px-2 py-1.5 cursor-pointer text-xs transition-colors ${
                                    conv.id === activeConversationId
                                        ? ct.sidebarActive
                                        : ct.sidebarInactive
                                }`}
                                onClick={() => switchConversation(conv)}
                            >
                                <MessageSquare size={10} className="flex-shrink-0" />
                                <span className="truncate flex-1">{conv.title}</span>
                                <button
                                    onClick={(e) => { e.stopPropagation(); handleDeleteConversation(conv.id); }}
                                    className={`opacity-0 group-hover:opacity-100 p-0.5 ${ct.textMuted} hover:text-red-400 transition-all`}
                                >
                                    <Trash2 size={10} />
                                </button>
                            </div>
                        ))}
                        {conversations.length === 0 && (
                            <div className={`px-2 py-4 text-center text-[10px] ${ct.textMuted}`}>{t('ai.history.noConversations')}</div>
                        )}
                    </div>
                </div>
            )}

            {/* Phase 4: Chat Search Overlay (#78) */}
            <ChatSearchOverlay
                messages={searchMessages}
                visible={showSearch}
                onClose={() => setShowSearch(false)}
                onHighlightMessage={handleSearchHighlightMessage}
            />

            {/* Chat History Manager: full-text search + bulk management */}
            <ChatHistoryManager
                visible={showHistoryManager}
                onClose={() => setShowHistoryManager(false)}
                onSessionDeleted={() => {
                    loadChatHistory(true);
                }}
                onNavigateToSession={async (sessionId) => {
                    let conv = conversations.find(c => c.id === sessionId);
                    if (!conv) {
                        // UX-002: Load session on-demand if not in local list
                        conv = await loadSession(sessionId) ?? undefined;
                    }
                    if (conv) switchConversation(conv);
                }}
            />

            {/* Extreme Mode security warning modal */}
            {showExtremeWarning && (
                <div className="fixed inset-0 z-[9999] flex items-center justify-center bg-black/70 backdrop-blur-sm" onClick={() => setShowExtremeWarning(false)} role="dialog" aria-modal="true" aria-label={t('ai.extremeMode.warningAria')}>
                    <div
                        className="w-[380px] rounded-lg border border-red-500/50 bg-[#0a0e17] shadow-2xl shadow-red-500/10 p-5 animate-scale-in"
                        onClick={(e) => e.stopPropagation()}
                    >
                        <div className="flex items-center gap-3 mb-4">
                            <div className="w-10 h-10 rounded-full bg-red-500/20 flex items-center justify-center shrink-0">
                                <AlertTriangle size={22} className="text-red-400" />
                            </div>
                            <div>
                                <h3 className="text-red-400 font-bold text-sm">{t('ai.extremeMode.title')}</h3>
                                <p className="text-gray-500 text-[10px] uppercase tracking-wider mt-0.5">{t('ai.extremeMode.securityWarning')}</p>
                            </div>
                        </div>
                        <div className="space-y-2 mb-4 text-xs text-gray-300 leading-relaxed">
                            <p>{t('ai.extremeMode.description')}</p>
                            <div className="flex items-start gap-2 p-2.5 rounded-lg bg-red-500/10 border border-red-500/20">
                                <ShieldAlert size={14} className="text-red-400 mt-0.5 shrink-0" />
                                <p className="text-red-300/90">{t('ai.extremeMode.warning')}</p>
                            </div>
                        </div>
                        <div className="flex gap-2">
                            <button
                                onClick={() => {
                                    setAgentMode('normal');
                                    localStorage.setItem('aeroftp_ai_agent_mode', 'normal');
                                    setShowExtremeWarning(false);
                                }}
                                className="flex-1 px-3 py-2 rounded-lg bg-gray-700/50 text-gray-300 text-xs hover:bg-gray-700 transition-colors"
                            >
                                {t('ai.extremeMode.disable')}
                            </button>
                            <button
                                onClick={() => setShowExtremeWarning(false)}
                                className="flex-1 px-3 py-2 rounded-lg bg-red-500/20 border border-red-500/30 text-red-400 text-xs font-semibold hover:bg-red-500/30 transition-colors"
                            >
                                {t('ai.extremeMode.understood')}
                            </button>
                        </div>
                    </div>
                </div>
            )}

            {/* Messages Area */}
            <div ref={messageListRef} className="flex-1 overflow-y-auto" onClick={() => showExportMenu && setShowExportMenu(false)}>
                {messages.length === 0 ? (
                    /* Empty State - AeroAgent Welcome */
                    <div className="h-full flex flex-col items-center justify-center text-center px-6 py-6 gap-4">
                        {/* Logo + Title */}
                        <div className="flex flex-col items-center gap-2">
                            <div className="w-11 h-11 rounded-full bg-purple-600/20 flex items-center justify-center">
                                <Sparkles size={22} className="text-purple-400" />
                            </div>
                            <h3 className={`text-lg font-semibold ${ct.text}`}>
                                {t('ai.aeroAgent')}{' '}
                                <span className={`text-sm font-normal ${ct.textSecondary}`}>{AEROAGENT_VERSION}</span>
                            </h3>
                            <p className={`text-xs ${ct.textSecondary} max-w-xs`}>
                                {availableModels.length === 0 ? t('ai.welcomeSubtitleSetup') : t('ai.welcomeSubtitle')}
                            </p>
                        </div>

                        {/* API Key Banner: only when no providers configured */}
                        {availableModels.length === 0 && (
                            <button
                                onClick={() => setShowSettings(true)}
                                className={`flex items-center gap-2 px-4 py-2.5 rounded-lg border border-amber-500/30 bg-amber-500/10 hover:bg-amber-500/20 transition-colors text-amber-400 text-xs font-medium`}
                            >
                                <Key size={14} />
                                <span>{t('ai.welcomeConfigureProvider')}</span>
                                <Settings size={12} className="opacity-60" />
                            </button>
                        )}

                        {/* Capabilities Grid */}
                        <div className="w-full max-w-sm">
                            <div className={`text-[10px] uppercase tracking-wider ${ct.textSecondary} mb-2 opacity-60`}>
                                {t('ai.welcomeCapabilities')}
                            </div>
                            <div className="grid grid-cols-3 gap-1.5">
                                {[
                                    { icon: FolderOpen, label: t('ai.welcomeFiles'), desc: t('ai.welcomeFilesDesc') },
                                    { icon: FileCode, label: t('ai.welcomeCode'), desc: t('ai.welcomeCodeDesc') },
                                    { icon: Search, label: t('ai.welcomeSearch'), desc: t('ai.welcomeSearchDesc') },
                                    { icon: Archive, label: t('ai.welcomeArchives'), desc: t('ai.welcomeArchivesDesc') },
                                    { icon: Terminal, label: t('ai.welcomeShell'), desc: t('ai.welcomeShellDesc') },
                                    { icon: Shield, label: t('ai.welcomeVault'), desc: t('ai.welcomeVaultDesc') },
                                    { icon: RefreshCw, label: t('ai.welcomeSync'), desc: t('ai.welcomeSyncDesc') },
                                    { icon: Brain, label: t('ai.welcomeContext'), desc: t('ai.welcomeContextDesc') },
                                    { icon: Eye, label: t('ai.welcomeVision'), desc: t('ai.welcomeVisionDesc') },
                                ].map((item, i) => (
                                    <div key={i} className={`flex flex-col items-center gap-1 px-2 py-2 ${ct.bgSecondaryHalf} rounded-lg hover:scale-[1.02] transition-transform cursor-default`}>
                                        <item.icon size={16} className="text-purple-400" />
                                        <span className={`text-[11px] font-medium ${ct.text} leading-tight`}>{item.label}</span>
                                        <span className={`text-[9px] ${ct.textSecondary} leading-tight opacity-70`}>{item.desc}</span>
                                    </div>
                                ))}
                            </div>
                        </div>

                        {/* Quick Prompt Suggestions */}
                        <div className="w-full max-w-sm">
                            <div className={`text-[10px] uppercase tracking-wider ${ct.textSecondary} mb-2 opacity-60`}>
                                {t('ai.welcomeTryAsking')}
                            </div>
                            <div className="flex flex-col gap-1">
                                {(isConnected ? [
                                    t('ai.welcomePromptRemote1'),
                                    t('ai.welcomePromptRemote2'),
                                    t('ai.welcomePromptRemote3'),
                                ] : [
                                    t('ai.welcomePromptLocal1'),
                                    t('ai.welcomePromptLocal2'),
                                    t('ai.welcomePromptLocal3'),
                                ]).map((prompt, i) => (
                                    <button
                                        key={i}
                                        onClick={() => setInput(prompt)}
                                        className={`text-left text-xs px-3 py-2 ${ct.bgSecondaryHalf} rounded-lg ${ct.textSecondary} hover:text-purple-400 hover:bg-purple-500/10 transition-colors cursor-pointer`}
                                    >
                                        &ldquo;{prompt}&rdquo;
                                    </button>
                                ))}
                            </div>
                        </div>
                    </div>
                ) : (
                    /* Messages List */
                    <div className="p-4 space-y-4">
                        {messages.filter(m => m.role === 'user' || m.content || m.thinking).map((message) => (
                            <ChatMessageRow
                                key={message.id}
                                message={message}
                                ct={ct}
                                t={t}
                                isStreamingRow={isLoading && message.id === streamingMsgIdRef.current}
                                isExpanded={expandedMessages.has(message.id)}
                                isCopied={copiedId === message.id}
                                isExecutingPlan={executingTransferPlanId === message.id}
                                forkDisabled={isLoading}
                                editorFilePath={editorFilePath}
                                editorFileName={editorFileName}
                                editorFileIsRemote={editorFileIsRemote}
                                onToggleExpand={handleToggleExpand}
                                onCopy={handleCopyMessage}
                                onFork={handleForkMessage}
                                onExecutePlan={handleExecutePlanRow}
                                getProviderIcon={getProviderIcon}
                                isTransferPlanResultData={isTransferPlanResultData}
                                TransferPlanReview={TransferPlanReview}
                            />
                        ))}
                        {delegationView && (
                            <div className={`${ct.assistantMsg} rounded-lg border ${ct.border} px-4 py-3 text-xs space-y-2`}>
                                <div className="flex items-center justify-between gap-2">
                                    <span className="font-medium text-purple-400">{t('ai.delegateLocal')}</span>
                                    <span className={ct.textMuted}>{delegationStatusLabel(delegationView.status)}</span>
                                </div>
                                <div className={`${ct.textMuted} break-all`}>{t('ai.delegateLocalHint', { path: delegationView.root })}</div>
                                {delegationView.remoteProfiles.map(profile => (
                                    <div key={profile.id} className={`${ct.textMuted} break-all`}>{profile.name}: {profile.root}</div>
                                ))}
                                {delegationCardEntries(delegationView.workers, delegationView.events, delegationView.status === 'cancelled').map(({ childId, worker, status }, index) => {
                                    return (
                                        <div key={childId} className={`rounded border ${ct.border} px-2 py-1.5`}>
                                            <div className="flex justify-between gap-2">
                                                <span>{t('ai.worker')} {index + 1}{worker?.profileId
                                                    ? ` · ${delegationView.remoteProfiles.find(profile => profile.id === worker.profileId)?.name ?? worker.profileId}` : ''}</span>
                                                <span className={ct.textMuted}>{delegationStatusLabel(status)}</span>
                                            </div>
                                            {worker && <p className="mt-1 whitespace-pre-wrap break-words">{worker.summary}</p>}
                                            {worker?.observations?.map((observation, observationIndex) => (
                                                <div key={`${observation.tool}-${observationIndex}`} className={`${ct.textMuted} mt-1 break-all`}>
                                                    {observation.root_id ? `${observation.root_id}/` : ''}{observation.path}
                                                    {observation.size !== null && observation.size !== undefined ? ` · ${observation.size} B` : ''}
                                                </div>
                                            ))}
                                        </div>
                                    );
                                })}
                            </div>
                        )}
                        {isLoading && (toolRunning || !pendingToolCalls.some(tc => tc.status === 'pending')) && (
                            <div className="flex gap-3">
                                <div className={`${ct.bgHalf} rounded-lg px-4 py-2 ${ct.textSecondary} text-sm flex items-center gap-3`}>
                                    <GridSpinner size={14} className="text-purple-400 shrink-0" />
                                    {isAutoExecuting && autoStepCount > 1 ? (
                                        <>
                                            {agentMode === 'extreme' && <span className="text-red-400 font-bold animate-pulse mr-1 uppercase">{t('ai.agentMode.extreme')}</span>}
                                            <span>{t('ai.stepNumber', { step: autoStepCount })}</span>
                                            <span className="mx-1">-</span>
                                            <button
                                                onClick={requestStopGeneration}
                                                disabled={delegationView?.status === 'cancelling'}
                                                className="text-red-400 hover:text-red-300 text-xs underline"
                                            >
                                                {t('ai.stopGeneration')}
                                            </button>
                                        </>
                                    ) : (
                                        <span className="transition-opacity duration-300 flex items-center gap-2">
                                            {delegationView?.status === 'cancelling' ? t('ai.workerStopping') : thinkingMessage}
                                            {delegationView?.status !== 'cancelling' && thinkingIsTyping && (
                                                <span className="inline-block w-[3px] h-3.5 ml-0.5 bg-purple-400 rounded-[1px] animate-[blink_0.5s_infinite] align-middle"
                                                    style={{ animationTimingFunction: 'steps(1)' }} />
                                            )}
                                        </span>
                                    )}
                                    {/* Stop button: visible during any streaming or loading */}
                                    {!isAutoExecuting && (
                                        <button
                                            onClick={requestStopGeneration}
                                            disabled={delegationView?.status === 'cancelling'}
                                            className="ml-1 p-1 rounded hover:bg-red-500/20 text-gray-400 hover:text-red-400 transition-colors"
                                            title={t('ai.stopGeneration')}
                                        >
                                            <Square size={12} fill="currentColor" />
                                        </button>
                                    )}
                                </div>
                            </div>
                        )}
                        {/* Single tool approval (backward compat) */}
                        {pendingToolCalls.length === 1 && pendingToolCalls[0].status === 'pending' && (
                            <ToolApproval
                                toolCall={pendingToolCalls[0]}
                                allTools={allTools}
                                previewEdit={previewEdit}
                                allowSessionApproval={agentMode !== 'safe'}
                                onApprove={async (rememberForSession?: boolean) => {
                                    setIsLoading(true);
                                    const tc0 = pendingToolCalls[0];
                                    const context = multiStepContextRef.current;
                                    if (!context || activeTurnRef.current !== context.aiRequest.turn_scope) { setIsLoading(false); return; }
                                    showRunning([tc0]);
                                    const toolResult = await executeToolWithHistory(tc0, context.messageHistory, context.aiRequest.turn_scope, { rememberForSession, panelApproved: true });
                                    if (autoStopRef.current || activeTurnRef.current !== context.aiRequest.turn_scope) return;
                                    setPendingToolCalls([]);
                                    if (toolResult.content && multiStepContextRef.current && !autoStopRef.current) {
                                        const ctx = multiStepContextRef.current;
                                        multiStepContextRef.current = null;
                                        await executeMultiStep(toolResult.content, ctx.aiRequest, ctx.messageHistory, ctx.modelInfo, ctx.modelDef);
                                    } else {
                                        setIsLoading(false);
                                    }
                                }}
                                onReject={() => {
                                    multiStepContextRef.current = null;
                                    setPendingToolCalls([]);
                                    const rejectedMsg: Message = {
                                        id: crypto.randomUUID(),
                                        role: 'assistant',
                                        content: 'Operation cancelled.',
                                        refusedTools: pendingToolCalls.map(call => call.toolName),
                                        timestamp: new Date(),
                                    };
                                    setMessages(prev => [...prev, rejectedMsg]);
                                }}
                            />
                        )}
                        {/* Batch tool approval (parallel tool calls) */}
                        {pendingToolCalls.length > 1 && (
                            <BatchToolApproval
                                toolCalls={pendingToolCalls}
                                allTools={allTools}
                                previewEdit={previewEdit}
                                onApproveAll={async () => {
                                    setIsLoading(true);
                                    const levels = buildExecutionLevels(pendingToolCalls);
                                    // The user approved these in the panel: in expert mode that
                                    // is the confirmation, so no second one per tool.
                                    const context = multiStepContextRef.current;
                                    if (!context || activeTurnRef.current !== context.aiRequest.turn_scope) { setIsLoading(false); return; }
                                    showRunning(pendingToolCalls);
                                    const results = await executePipeline(levels, tc =>
                                        executeToolWithHistory(tc, context.messageHistory, context.aiRequest.turn_scope, { panelApproved: true }));
                                    if (autoStopRef.current || activeTurnRef.current !== context.aiRequest.turn_scope) return;
                                    setPendingToolCalls([]);
                                    const combinedResult = joinToolOutcomes(results);
                                    if (combinedResult && multiStepContextRef.current && !autoStopRef.current) {
                                        const ctx = multiStepContextRef.current;
                                        multiStepContextRef.current = null;
                                        await executeMultiStep(combinedResult, ctx.aiRequest, ctx.messageHistory, ctx.modelInfo, ctx.modelDef);
                                    } else {
                                        setIsLoading(false);
                                    }
                                }}
                                onApproveSingle={async (id: string) => {
                                    setIsLoading(true);
                                    const tc = pendingToolCalls.find(t => t.id === id);
                                    if (!tc) { setIsLoading(false); return; }
                                    const context = multiStepContextRef.current;
                                    if (!context || activeTurnRef.current !== context.aiRequest.turn_scope) { setIsLoading(false); return; }
                                    showRunning([tc]);
                                    const result = await executeToolWithHistory(tc, context.messageHistory, context.aiRequest.turn_scope, { panelApproved: true });
                                    if (autoStopRef.current || activeTurnRef.current !== context.aiRequest.turn_scope) return;
                                    const remaining = pendingToolCalls.filter(t => t.id !== id);
                                    setPendingToolCalls(remaining);
                                    if (remaining.length === 0 && result.content && multiStepContextRef.current && !autoStopRef.current) {
                                        const ctx = multiStepContextRef.current;
                                        multiStepContextRef.current = null;
                                        await executeMultiStep(result.content, ctx.aiRequest, ctx.messageHistory, ctx.modelInfo, ctx.modelDef);
                                    } else {
                                        setIsLoading(false);
                                    }
                                }}
                                onRejectAll={() => {
                                    multiStepContextRef.current = null;
                                    setPendingToolCalls([]);
                                    const rejectedMsg: Message = {
                                        id: crypto.randomUUID(),
                                        role: 'assistant',
                                        content: 'All operations cancelled.',
                                        refusedTools: pendingToolCalls.map(call => call.toolName),
                                        timestamp: new Date(),
                                    };
                                    setMessages(prev => [...prev, rejectedMsg]);
                                }}
                            />
                        )}
                        <div ref={messagesEndRef} />
                    </div>
                )}
            </div>

            </div>{/* end flex row (sidebar + messages) */}

            {/* Input Area - Antigravity Style - All inside one box */}
            <div className="p-3">
                {historyUnsaved && (
                    <div role="status" className="flex items-center gap-1.5 mb-2 text-xs text-amber-500">
                        <AlertTriangle size={12} className="shrink-0" />
                        {t('ai.chatHistory')}: {t('toast.saveFailed')}
                    </div>
                )}
                <div className={`relative ${ct.inputBg} border rounded-lg focus-within:border-purple-500 transition-colors`} data-aichat-input>
                    {/* Phase 4: Prompt template selector (#75) */}
                    <PromptTemplateSelector
                        input={input}
                        templates={DEFAULT_TEMPLATES}
                        onSelect={handleTemplateSelect}
                        onDismiss={() => setShowTemplates(false)}
                        visible={showTemplates}
                    />
                    {/* Phase 3: Token budget indicator (#71) */}
                    <TokenBudgetIndicator budget={tokenBudgetData} compact />
                    {/* Attached Images Preview Strip */}
                    {attachedImages.length > 0 && (
                        <div className={`flex gap-2 px-3 py-2 border-b ${ct.border} overflow-x-auto`}>
                            {attachedImages.map((img, i) => (
                                <div key={i} className="relative group shrink-0">
                                    <img src={img.preview} alt={t('ai.attachedImageAlt')} className={`h-12 w-12 object-cover rounded border ${ct.borderSolid}`} />
                                    <button
                                        onClick={() => removeImage(i)}
                                        className="absolute -top-1.5 -right-1.5 w-4 h-4 bg-red-500 rounded-full text-white text-[10px] flex items-center justify-center opacity-0 group-hover:opacity-100 transition-opacity"
                                        title={t('ai.removeImage')}
                                    >
                                        <X size={10} />
                                    </button>
                                </div>
                            ))}
                        </div>
                    )}
                    {mentionCandidates.length > 0 && (
                        <div className={`flex flex-wrap gap-1.5 px-3 py-2 border-b ${ct.border}`}>
                            {mentionCandidates.map(path => (
                                <span
                                    key={path}
                                    className={`max-w-[220px] truncate rounded-md border ${ct.borderSolid} px-2 py-0.5 text-[11px] ${ct.textSecondary}`}
                                    title={`@${path}`}
                                >
                                    @{path}
                                </span>
                            ))}
                        </div>
                    )}
                    {/* Input Row */}
                    <div className="flex gap-2 items-start px-3 py-2">
                        <textarea
                            ref={inputRef}
                            value={input}
                            onChange={(e) => {
                                const val = e.target.value;
                                setInput(val);
                                // Phase 4: Show/hide template selector on / prefix
                                setShowTemplates(val.startsWith('/'));
                                // Auto-resize
                                e.target.style.height = 'auto';
                                e.target.style.height = Math.min(e.target.scrollHeight, 120) + 'px';
                            }}
                            onKeyDown={(e) => {
                                if (e.key === 'Enter' && !e.shiftKey) {
                                    e.preventDefault();
                                    if (delegateLocal) void handleDelegateSend();
                                    else void handleSend();
                                }
                            }}
                            onPaste={handlePaste}
                            placeholder={t('ai.askPlaceholder')}
                            className={`flex-1 bg-transparent text-sm ${ct.inputText} focus:outline-none resize-none min-h-[24px] max-h-[120px]`}
                            rows={1}
                        />
                        <button
                            onClick={handleImagePick}
                            disabled={delegateLocal || attachedImages.length >= MAX_IMAGES}
                            className={`p-1.5 rounded transition-colors ${
                                attachedImages.length >= MAX_IMAGES
                                    ? 'text-gray-600 cursor-not-allowed'
                                    : ct.btn
                            }`}
                            title={attachedImages.length >= MAX_IMAGES ? t('ai.imageLimitReached') : t('ai.attachImage')}
                        >
                            <ImageIcon size={16} />
                        </button>
                        <button
                            onClick={() => void toggleListening()}
                            disabled={!voiceSupported || isLoading || isTranscribingAudio}
                            className={`p-1.5 rounded transition-colors ${isListening
                                ? 'text-red-400 bg-red-500/20'
                                : isTranscribingAudio
                                    ? 'text-cyan-300 bg-cyan-500/15'
                                    : ct.btn} ${(!voiceSupported || isLoading || isTranscribingAudio) && !isListening ? 'opacity-60 cursor-not-allowed' : ''}`}
                            title={!voiceSupported
                                ? t('ai.speechNotSupported')
                                : isTranscribingAudio
                                    ? t('ai.transcribingLocally')
                                    : isListening
                                        ? t('ai.stopListening')
                                        : t('ai.voiceInput')}
                        >
                            {isTranscribingAudio ? <RefreshCw size={16} className="animate-spin" /> : isListening ? <MicOff size={16} /> : <Mic size={16} />}
                        </button>
                        <button
                            onClick={isLoading ? requestStopGeneration : delegateLocal ? handleDelegateSend : handleSend}
                            disabled={(isLoading && delegationView?.status === 'cancelling') || (!isLoading && ((!input.trim() && attachedImages.length === 0) || (delegateLocal && (!localPath || attachedImages.length > 0))))}
                            title={isLoading ? t(delegationView?.status === 'cancelling' ? 'ai.workerStopping' : 'ai.stopGeneration') : undefined}
                            aria-label={isLoading ? t(delegationView?.status === 'cancelling' ? 'ai.workerStopping' : 'ai.stopGeneration') : undefined}
                            className={`p-1.5 rounded transition-colors ${isLoading
                                ? 'text-red-400 hover:text-red-300 hover:bg-red-500/20'
                                : 'text-purple-400 hover:text-purple-300 disabled:text-gray-600 disabled:cursor-not-allowed'}`}
                        >
                            {isLoading ? <Square size={16} fill="currentColor" /> : <Send size={16} />}
                        </button>
                    </div>

                    {delegateLocal && localPath && (
                        <div className={`px-3 pb-2 text-[11px] ${ct.textMuted} break-all space-y-1`}>
                            <div>{t('ai.delegateLocalHint', { path: localPath })}</div>
                            <div>{t('ai.delegateRemoteProfiles')}</div>
                            {remoteWorkerProfiles.length === 0 && <div>{t('ai.delegateRemoteEmpty')}</div>}
                            <div className="flex flex-wrap gap-2">
                                {remoteWorkerProfiles.map(profile => (
                                    <label key={profile.id} className={`flex items-center gap-1 rounded border ${ct.border} px-2 py-1`}>
                                        <input type="checkbox" checked={selectedRemoteWorkerIds.includes(profile.id)}
                                            disabled={isLoading || (!selectedRemoteWorkerIds.includes(profile.id) && selectedRemoteWorkerIds.length >= 2)}
                                            onChange={() => setSelectedRemoteWorkerIds(previous => previous.includes(profile.id)
                                                ? previous.filter(id => id !== profile.id) : [...previous, profile.id].slice(0, 2))} />
                                        <span>{profile.name} · {profile.root}</span>
                                    </label>
                                ))}
                            </div>
                        </div>
                    )}

                    {voiceStatus && (
                        <div className={`px-3 pb-2 text-[11px] ${ct.textMuted}`}>
                            {voiceStatus}
                        </div>
                    )}

                    {/* Bottom Row - Model Selector + Disclaimer (inside the box) */}
                    <div className={`flex items-center justify-between px-3 py-2 border-t ${ct.border} text-xs`}>
                        <div className="flex items-center gap-3">
                            {/* Context Menu for adding paths */}
                            <div className="relative">
                                <button
                                    onClick={() => setShowContextMenu(!showContextMenu)}
                                    className={`${ct.textMuted} ${ct.textHover} transition-colors`}
                                    title={t('ai.addContext')}
                                >+</button>

                                {showContextMenu && (
                                    <div className={`absolute left-0 bottom-full mb-1 ${ct.dropdown} border rounded-lg z-20 py-1 min-w-[200px]`}>
                                        <div className={`px-3 py-1.5 text-[10px] ${ct.textMuted} border-b ${ct.border}`}>{t('ai.insertPath')}</div>

                                        {remotePath && (
                                            <button
                                                onClick={() => {
                                                    setInput(prev => prev + (prev ? ' ' : '') + `@remote:${remotePath}`);
                                                    setShowContextMenu(false);
                                                    inputRef.current?.focus();
                                                }}
                                                className={`w-full px-3 py-2 text-left ${ct.dropdownItem} flex items-center gap-2`}
                                            >
                                                <span className="text-green-400">🌐</span>
                                                <div className="flex flex-col">
                                                    <span className={ct.dropdownText}>{t('ai.remotePath')}</span>
                                                    <span className={`${ct.textMuted} text-[10px] truncate max-w-[160px]`}>{remotePath}</span>
                                                </div>
                                            </button>
                                        )}

                                        {localPath && (
                                            <button
                                                onClick={() => {
                                                    setInput(prev => prev + (prev ? ' ' : '') + `@local:${localPath}`);
                                                    setShowContextMenu(false);
                                                    inputRef.current?.focus();
                                                }}
                                                className={`w-full px-3 py-2 text-left ${ct.dropdownItem} flex items-center gap-2`}
                                            >
                                                <span className="text-blue-400">📁</span>
                                                <div className="flex flex-col">
                                                    <span className={ct.dropdownText}>{t('ai.localPath')}</span>
                                                    <span className={`${ct.textMuted} text-[10px] truncate max-w-[160px]`}>{localPath}</span>
                                                </div>
                                            </button>
                                        )}

                                        {(!remotePath && !localPath) && (
                                            <div className={`px-3 py-2 ${ct.textMuted}`}>{t('ai.noPathsAvailable')}</div>
                                        )}

                                        <div className={`border-t ${ct.border} mt-1 pt-1`}>
                                            <button
                                                onClick={() => {
                                                    const text = `Remote: ${remotePath || 'N/A'}\nLocal: ${localPath || 'N/A'}`;
                                                    void copyText(text).catch(() => undefined);
                                                    setShowContextMenu(false);
                                                }}
                                                className={`w-full px-3 py-2 text-left ${ct.dropdownItem} flex items-center gap-2 ${ct.textSecondary}`}
                                            >
                                                <span>📋</span>
                                                <span>{t('ai.copyBothPaths')}</span>
                                            </button>
                                        </div>
                                    </div>
                                )}
                            </div>

                            <div className="relative">
                                <button
                                    onClick={() => { loadModels(); setShowModelSelector(!showModelSelector); }}
                                    className={`flex items-center gap-1.5 ${ct.textSecondary} ${ct.textHover} transition-colors`}
                                >
                                    {selectedModel ? (
                                        <>
                                            {getProviderIcon(selectedModel.providerType, 12)}
                                            <span>{selectedModel.displayName}</span>
                                        </>
                                    ) : (() => {
                                        if (cachedAiSettings?.autoRouting?.enabled) {
                                            return <><span>🤖</span><span className="text-purple-300">{t('ai.auto')}</span></>;
                                        }
                                        return <span>{t('ai.selectModel')}</span>;
                                    })()}
                                    <ChevronDown size={12} />
                                </button>

                                {showModelSelector && (
                                    <div className={`absolute left-0 bottom-full mb-1 ${ct.dropdown} border rounded-lg z-10 py-1 min-w-[260px] max-h-[300px] overflow-y-auto`}>
                                        {/* Auto option when auto-routing is enabled */}
                                        {(() => {
                                            if (cachedAiSettings?.autoRouting?.enabled) {
                                                return (
                                                    <button
                                                        onClick={() => { cancelActiveStream(); setPendingToolCalls([]); setSelectedModel(null); setShowModelSelector(false); }}
                                                        className={`w-full px-3 py-2 text-left text-xs ${ct.dropdownItem} flex items-center gap-2.5 border-b ${ct.border} ${!selectedModel ? 'bg-purple-600/20' : ''}`}
                                                    >
                                                        <span className="w-4">🤖</span>
                                                        <div className="flex flex-col flex-1">
                                                            <span className="font-medium text-purple-300">{t('ai.autoSmartRouting')}</span>
                                                            <span className="text-gray-500 text-[10px]">{t('ai.automaticModelSelection')}</span>
                                                        </div>
                                                        {!selectedModel && <span className="text-purple-400">✓</span>}
                                                    </button>
                                                );
                                            }
                                            return null;
                                        })()}

                                        {availableModels.length === 0 ? (
                                            <div className={`px-3 py-2 text-xs ${ct.textSecondary}`}>{t('ai.noModelsConfigured')}</div>
                                        ) : (
                                            availableModels.map(model => (
                                                <button
                                                    key={model.modelId}
                                                    onClick={() => { cancelActiveStream(); setPendingToolCalls([]); setSelectedModel(model); setShowModelSelector(false); }}
                                                    className={`w-full px-3 py-2 text-left text-xs ${ct.dropdownItem} flex items-center gap-2.5 ${selectedModel?.modelId === model.modelId ? ct.modelSelected : ''}`}
                                                >
                                                    <span className="w-4">{getProviderIcon(model.providerType, 14)}</span>
                                                    <div className="flex flex-col flex-1">
                                                        <span className={`font-medium ${ct.dropdownText}`}>{model.displayName}</span>
                                                        <span className={`${ct.textMuted} text-[10px]`}>{model.providerName}</span>
                                                    </div>
                                                    {selectedModel?.modelId === model.modelId && <span className="text-green-400">✓</span>}
                                                </button>
                                            ))
                                        )}
                                    </div>
                                )}
                            </div>

                            {localPath && (
                                <button
                                    type="button"
                                    onClick={() => setDelegateLocal(previous => !previous)}
                                    disabled={isLoading || attachedImages.length > 0}
                                    aria-pressed={delegateLocal}
                                    title={t('ai.delegateLocalHint', { path: localPath })}
                                    className={`flex items-center gap-1 rounded px-1.5 py-0.5 transition-colors ${delegateLocal ? 'bg-purple-500/20 text-purple-300' : ct.textMuted} disabled:opacity-40`}
                                >
                                    <Bot size={12} />{t('ai.delegateLocal')}
                                </button>
                            )}
                        </div>

                        {/* The conversation's tokens, as the providers reported them */}
                        {conversationTokens !== null && (
                            <span className="text-[10px] text-gray-500">{t('ai.tokens.countShort', { count: conversationTokens.toLocaleString() })}</span>
                        )}
                        {/* AI Disclaimer */}
                        <span className={`text-[10px] ${ct.textMuted}`}>{t('ai.disclaimer')}</span>
                    </div>
                </div>
            </div>

            {/* AI Settings Panel */}
            <AISettingsPanel isOpen={showSettings} onClose={() => setShowSettings(false)} />
        </div>
    );
};

export default AIChat;
