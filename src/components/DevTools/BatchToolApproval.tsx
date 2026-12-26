// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useState, useEffect, useCallback } from 'react';
import { Check, X, ChevronDown, ChevronRight, Loader2, Shield, ShieldAlert, ShieldCheck } from 'lucide-react';
import { AgentToolCall, AITool, getToolByName, getToolByNameFromAll, DangerLevel, requestsNonAtomicReplace } from '../../types/tools';
import { DiffPreview } from './DiffPreview';
import { CodingPatchReview } from './CodingPatchReview';
import { CodingCheckpointRestoreReview } from './CodingCheckpointRestoreReview';
import { CodingGitApprovalPreview } from './CodingGitReview';
import { CodingChecksApprovalPreview, CodingVerifyApprovalPreview } from './CodingChecksReview';
import { ToolProgressIndicator } from './ToolProgressIndicator';
import { useI18n } from '../../i18n';
import { getToolLabel } from './aiChatToolLabels';
import type { PreviewEdit } from './aiChatTurnTarget';

interface BatchToolApprovalProps {
    toolCalls: AgentToolCall[];
    onApproveAll: () => void;
    onApproveSingle: (id: string) => void;
    onRejectAll: () => void;
    allTools?: AITool[];
    /** Asks for the preview of an edit as a call of the turn, which Stop ends. */
    previewEdit?: PreviewEdit;
}

const dangerConfig: Record<DangerLevel, { accent: string; icon: typeof Shield }> = {
    safe: { accent: 'border-l-blue-500', icon: ShieldCheck },
    medium: { accent: 'border-l-yellow-500', icon: Shield },
    high: { accent: 'border-l-red-500', icon: ShieldAlert },
};

function getMainArg(toolName: string, args: Record<string, unknown>): string {
    const path = (args.path || args.local_path || args.remote_path || args.from || args.workspace_root) as string | undefined;
    if (path) {
        const parts = path.replace(/\\/g, '/').split('/');
        return parts[parts.length - 1] || path;
    }
    const checkpointId = args.checkpoint_id as string | undefined;
    if (checkpointId) return checkpointId.length > 40 ? checkpointId.slice(0, 40) + '...' : checkpointId;
    const command = args.command as string | undefined;
    if (command) return command.length > 40 ? command.slice(0, 40) + '...' : command;
    return '';
}

/** Sub-component for individual batch tool items with independent diff preview state */
const BatchToolItem: React.FC<{
    tc: AgentToolCall;
    allTools?: AITool[];
    onApproveSingle: (id: string) => void;
    /** Another call of the group runs: this one is asked again when it ends. */
    waits: boolean;
    expandedId: string | null;
    setExpandedId: (id: string | null) => void;
    t: (key: string, params?: Record<string, string | number>) => string;
    /** Asks for the preview of an edit as a call of the turn, which Stop ends. */
    previewEdit?: PreviewEdit;
}> = ({ tc, allTools, onApproveSingle, waits, expandedId, setExpandedId, t, previewEdit }) => {
    const [diffData, setDiffData] = useState<{ original: string; modified: string } | null>(null);
    const [diffLoading, setDiffLoading] = useState(false);
    const [diffError, setDiffError] = useState<string | null>(null);
    const isEditTool = tc.toolName === 'local_edit' || tc.toolName === 'remote_edit';
    const nonAtomicReplace = requestsNonAtomicReplace(tc);
    const isPatchTool = tc.toolName === 'coding_apply_patch';
    const isCheckpointRestoreTool = tc.toolName === 'coding_checkpoint_restore';
    const isGitMutationTool = tc.toolName === 'coding_git_stage' || tc.toolName === 'coding_git_commit';
    const isRunCheckTool = tc.toolName === 'coding_run_checks';
    const isVerifyTool = tc.toolName === 'coding_verify';
    const verifyChecks = Array.isArray(tc.args.checks)
        ? tc.args.checks.filter((c): c is string => typeof c === 'string')
        : undefined;
    const verifyContinueOnFailure = tc.args.continue_on_failure === true;
    const patchText = typeof tc.args.patch === 'string' ? tc.args.patch : undefined;
    const workspaceRoot = typeof tc.args.workspace_root === 'string' ? tc.args.workspace_root : undefined;
    const patchDryRun = tc.args.dry_run === true;
    const restoreCheckpointId = typeof tc.args.checkpoint_id === 'string' ? tc.args.checkpoint_id : undefined;
    const restorePaths = Array.isArray(tc.args.paths)
        ? tc.args.paths.filter((path): path is string => typeof path === 'string')
        : undefined;
    const restoreDryRun = tc.args.dry_run === true;
    const gitPaths = Array.isArray(tc.args.paths)
        ? tc.args.paths.filter((path): path is string => typeof path === 'string')
        : undefined;
    const gitDryRun = tc.args.dry_run === true;
    const gitCommitMessage = typeof tc.args.message === 'string' ? tc.args.message : undefined;
    const runCheckName = typeof tc.args.check === 'string' ? tc.args.check : undefined;
    const runCheckFilter = typeof tc.args.filter === 'string' ? tc.args.filter : undefined;
    const runCheckTimeout = typeof tc.args.timeout_secs === 'number' ? tc.args.timeout_secs : undefined;

    const tool = allTools ? getToolByNameFromAll(tc.toolName, allTools) : getToolByName(tc.toolName);
    const dangerLevel = tool?.dangerLevel || 'medium';
    const config = dangerConfig[dangerLevel];
    const DangerIcon = config.icon;
    const label = getToolLabel(tc.toolName, t);
    const mainArg = getMainArg(tc.toolName, tc.args);
    const isExpanded = expandedId === tc.id;
    const isExecuting = tc.status === 'executing';
    const isCompleted = tc.status === 'completed';
    const isError = tc.status === 'error';

    useEffect(() => {
        if (!previewEdit || !isEditTool || tc.status !== 'pending') return;
        setDiffLoading(true);
        void previewEdit({
            path: tc.args.path,
            find: tc.args.find,
            replace: tc.args.replace,
            replace_all: tc.args.replace_all ?? true,
            remote: tc.toolName === 'remote_edit',
        })
        .then((result: unknown) => {
            const r = result as Record<string, unknown>;
            if (r.success) setDiffData({ original: r.original as string, modified: r.modified as string });
        })
        .catch((err: unknown) => setDiffError(String(err)))
        .finally(() => setDiffLoading(false));
    }, [previewEdit, isEditTool, tc.args.find, tc.args.path, tc.args.replace, tc.args.replace_all, tc.id, tc.status, tc.toolName]);

    return (
        <div className={`border-l-2 ${config.accent} text-xs`} role="listitem">
            <div className="flex items-center gap-1.5 px-2 py-1.5">
                <DangerIcon size={12} className={
                    dangerLevel === 'high' ? 'text-red-600 dark:text-red-400' :
                    dangerLevel === 'medium' ? 'text-yellow-700 dark:text-yellow-400' : 'text-blue-600 dark:text-blue-400'
                } />
                <span className="font-mono text-gray-800 dark:text-gray-200 font-medium">{label}</span>
                {mainArg && (
                    <>
                        <span className="text-gray-600 dark:text-gray-400">{'\u2039'}</span>
                        <span className="text-purple-700 dark:text-purple-300 font-mono truncate max-w-[160px]">{mainArg}</span>
                    </>
                )}
                {nonAtomicReplace && (
                    <span className="text-yellow-800 dark:text-yellow-400 text-[11px]">
                        {'\u26A0'} {t('ai.toolApproval.nonAtomicReplace') || 'Non-atomic replace: the file is briefly missing'}
                    </span>
                )}

                {/* Expand toggle */}
                {Object.keys(tc.args).length > 1 && tc.status === 'pending' && (
                    <button
                        onClick={() => setExpandedId(isExpanded ? null : tc.id)}
                        className="text-gray-600 hover:text-gray-800 dark:text-gray-500 dark:hover:text-gray-300 p-0.5"
                        aria-expanded={isExpanded}
                        aria-label={t('ai.toolApproval.toggleDetails') || 'Toggle details'}
                    >
                        {isExpanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                    </button>
                )}

                {/* Status */}
                {isExecuting && (
                    <span className="ml-auto flex items-center gap-1 text-yellow-800 dark:text-yellow-400">
                        <Loader2 size={11} className="animate-spin" /> {t('ai.batch.running') || 'Running...'}
                    </span>
                )}
                {isCompleted && (
                    <span className="ml-auto flex items-center gap-1 text-green-800 dark:text-green-400">
                        <Check size={11} /> {t('ai.batch.done') || 'Done'}
                    </span>
                )}
                {isError && (
                    <span className="ml-auto text-red-700 dark:text-red-400 truncate max-w-[200px]">
                        {t('ai.batch.failed') || 'Failed'}{tc.error ? `: ${tc.error}` : ''}
                    </span>
                )}

                {/* Per-item approve button */}
                {tc.status === 'pending' && !waits && (
                    <button
                        onClick={() => onApproveSingle(tc.id)}
                        disabled={tc.validation && !tc.validation.valid}
                        className={`ml-auto p-1 rounded ${
                            tc.validation && !tc.validation.valid
                                ? 'opacity-50 cursor-not-allowed text-gray-500'
                                : 'hover:bg-gray-200 text-green-800 dark:hover:bg-gray-700 dark:text-green-400 dark:hover:text-green-300'
                        }`}
                        title={tc.validation && !tc.validation.valid ? (t('ai.tool.validationBlocked') || 'Blocked: validation failed') : (t('ai.batch.allowThis') || 'Allow this tool')}
                        aria-label={t('ai.toolApproval.approveThis') || 'Approve this tool call'}
                    >
                        <Check size={11} />
                    </button>
                )}
            </div>

            {/* Progress indicator for long-running tools */}
            {isExecuting && (
                <ToolProgressIndicator toolName={tc.toolName} />
            )}

            {/* The previews are made for a dark ground: they keep one in the light themes. */}
            {isEditTool && diffLoading && (
                <div className="px-3 py-1.5 text-[11px] text-gray-600 dark:text-gray-400 flex items-center gap-1">
                    <Loader2 size={10} className="animate-spin" />
                    {t('ai.tool.loadingDiff') || 'Loading diff preview...'}
                </div>
            )}
            {isEditTool && diffData && tc.status === 'pending' && (
                <div className="rounded-lg bg-gray-900 dark:bg-transparent">
                    <DiffPreview
                        originalContent={diffData.original}
                        modifiedContent={diffData.modified}
                        fileName={String(tc.args.path || '')}
                        showActions={false}
                    />
                </div>
            )}
            {isEditTool && diffError && (
                <div className="px-3 py-1 text-[11px] text-yellow-800 dark:text-yellow-400">
                    {t('ai.tool.previewUnavailable') || 'Preview unavailable:'} {diffError}
                </div>
            )}

            {isPatchTool && tc.status === 'pending' && (
                <div className="mx-3 mb-2 rounded-lg bg-gray-900 dark:bg-transparent">
                    <CodingPatchReview
                        patchText={patchText}
                        workspaceRoot={workspaceRoot}
                        dryRun={patchDryRun}
                        mode="approval"
                    />
                </div>
            )}

            {isCheckpointRestoreTool && tc.status === 'pending' && (
                <div className="mx-3 mb-2 rounded-lg bg-gray-900 dark:bg-transparent">
                    <CodingCheckpointRestoreReview
                        checkpointId={restoreCheckpointId}
                        paths={restorePaths}
                        dryRun={restoreDryRun}
                        mode="approval"
                    />
                </div>
            )}

            {isGitMutationTool && tc.status === 'pending' && (
                <div className="mx-3 mb-2 rounded-lg bg-gray-900 dark:bg-transparent">
                    <CodingGitApprovalPreview
                        toolName={tc.toolName}
                        workspaceRoot={workspaceRoot}
                        paths={gitPaths}
                        dryRun={gitDryRun}
                        commitMessage={gitCommitMessage}
                    />
                </div>
            )}

            {isRunCheckTool && tc.status === 'pending' && (
                <div className="mx-3 mb-2 rounded-lg bg-gray-900 dark:bg-transparent">
                    <CodingChecksApprovalPreview
                        workspaceRoot={workspaceRoot}
                        check={runCheckName}
                        filter={runCheckFilter}
                        timeoutSecs={runCheckTimeout}
                    />
                </div>
            )}

            {isVerifyTool && tc.status === 'pending' && (
                <div className="mx-3 mb-2 rounded-lg bg-gray-900 dark:bg-transparent">
                    <CodingVerifyApprovalPreview
                        workspaceRoot={workspaceRoot}
                        checks={verifyChecks}
                        continueOnFailure={verifyContinueOnFailure}
                    />
                </div>
            )}

            {/* Validation errors/warnings */}
            {tc.validation && !tc.validation.valid && (
                <div className="px-3 py-1 text-[11px]">
                    {tc.validation.errors.map((err, i) => (
                        <div key={`err-${i}`} className="text-red-700 dark:text-red-400 flex items-center gap-1">
                            <span>{'\u2715'}</span> {err}
                        </div>
                    ))}
                </div>
            )}
            {tc.validation && tc.validation.warnings.length > 0 && (
                <div className="px-3 py-1 text-[11px]">
                    {tc.validation.warnings.map((warn, i) => (
                        <div key={`warn-${i}`} className="text-yellow-800 dark:text-yellow-400 flex items-center gap-1">
                            <span>{'\u26A0'}</span> {warn}
                        </div>
                    ))}
                </div>
            )}

            {/* Expandable args */}
            {isExpanded && tc.status === 'pending' && (
                <div className="px-3 pb-1.5 font-mono text-[11px] border-t border-gray-700/30">
                    {Object.entries(tc.args).map(([key, value]) => (
                        <div key={key} className="flex gap-1 py-0.5">
                            <span className="text-gray-600 dark:text-gray-400">{key}:</span>
                            <span className="text-gray-800 dark:text-gray-300 break-all">{String(value as string)}</span>
                        </div>
                    ))}
                </div>
            )}

            {/* Result display */}
            {tc.result != null && (
                <div className="px-3 pb-1.5 text-[11px] text-gray-700 dark:text-gray-400 max-h-20 overflow-auto border-t border-gray-700/30">
                    <pre className="whitespace-pre-wrap">
                        {typeof tc.result === 'string' ? tc.result : JSON.stringify(tc.result as Record<string, unknown>, null, 2)}
                    </pre>
                </div>
            )}
        </div>
    );
};

export const BatchToolApproval: React.FC<BatchToolApprovalProps> = ({
    toolCalls,
    onApproveAll,
    onApproveSingle,
    onRejectAll,
    allTools,
    previewEdit,
}) => {
    const [expandedId, setExpandedId] = useState<string | null>(null);
    const [justApproved, setJustApproved] = useState(false);
    const i18n = useI18n();
    const { t } = i18n;

    const handleApproveAll = useCallback(() => {
        if (justApproved) return;
        setJustApproved(true);
        onApproveAll();
        setTimeout(() => setJustApproved(false), 500);
    }, [onApproveAll, justApproved]);

    const resolveTool = (name: string) =>
        allTools ? getToolByNameFromAll(name, allTools) : getToolByName(name);

    const hasHigh = toolCalls.some(tc => {
        const tool = resolveTool(tc.toolName);
        return tool?.dangerLevel === 'high';
    });

    // "Reject all" would say that the call that runs was refused too.
    const running = toolCalls.some(tc => tc.status === 'executing');
    const hasInvalidPending = toolCalls.some(tc => tc.status === 'pending' && tc.validation && !tc.validation.valid);

    return (
        <div className="my-2 border border-gray-700/50 rounded-lg overflow-hidden bg-gray-100 dark:bg-gray-800/30" role="region" aria-label={t('ai.toolApproval.panelAria')}>
            {/* Header */}
            <div className="px-3 py-1.5 bg-gray-200 dark:bg-gray-800/60 flex items-center gap-2 text-xs text-gray-800 dark:text-gray-300 border-b border-gray-700/50">
                <Shield size={12} className="text-yellow-700 dark:text-yellow-400" />
                <span className="font-medium">
                    {t('ai.batch.pendingApprovalCount', { count: toolCalls.length })}
                </span>
            </div>

            {/* Tool call list */}
            <div role="list">
                {toolCalls.map((tc) => (
                    <BatchToolItem
                        key={tc.id}
                        tc={tc}
                        allTools={allTools}
                        onApproveSingle={onApproveSingle}
                        waits={running}
                        expandedId={expandedId}
                        setExpandedId={setExpandedId}
                        t={t}
                        previewEdit={previewEdit}
                    />
                ))}
            </div>

            {/* Footer actions */}
            {!running && toolCalls.some(tc => tc.status === 'pending') && (
                <div className="flex items-center gap-2 px-3 py-2 border-t border-gray-700/50 bg-gray-200 dark:bg-gray-800/40">
                    <button
                        onClick={handleApproveAll}
                        disabled={justApproved || hasInvalidPending}
                        className={`flex items-center gap-1 px-3 py-1 rounded text-[11px] font-medium transition-colors ${
                            justApproved || hasInvalidPending
                                ? 'opacity-50 cursor-not-allowed bg-gray-600 text-gray-400'
                                : hasHigh
                                    ? 'bg-red-600 hover:bg-red-700 dark:bg-red-600/80 dark:hover:bg-red-500 text-white'
                                    : 'bg-green-700 hover:bg-green-800 dark:bg-green-600/80 dark:hover:bg-green-500 text-white'
                        }`}
                        aria-label={t('ai.toolApproval.allowAllCalls') || 'Allow all tool calls'}
                    >
                        <Check size={10} />
                        {t('ai.batch.allowAll') || 'Allow All'}
                    </button>
                    <button
                        onClick={onRejectAll}
                        className="flex items-center gap-1 px-3 py-1 rounded text-[11px] font-medium bg-gray-300 hover:bg-gray-400 text-gray-800 dark:bg-gray-700/80 dark:hover:bg-gray-600 dark:text-gray-200 transition-colors"
                        aria-label={t('ai.toolApproval.rejectAllCalls') || 'Reject all tool calls'}
                    >
                        <X size={10} />
                        {t('ai.batch.rejectAll') || 'Reject All'}
                    </button>
                </div>
            )}
        </div>
    );
};

export default BatchToolApproval;
