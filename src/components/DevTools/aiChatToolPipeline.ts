// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { AgentToolCall } from '../../types/tools';
import { toolErrorText, toolFailed, type ToolOutcome } from './aiChatToolOutcome';

interface ExecutionLevel {
    tools: AgentToolCall[];
}

/**
 * Extract all paths from a tool call's arguments.
 */
function extractPaths(args: Record<string, unknown>): string[] {
    const paths: string[] = [];
    for (const key of ['path', 'local_path', 'remote_path', 'from', 'to', 'workspace_root', 'file']) {
        const val = args[key];
        if (typeof val === 'string' && val.trim()) {
            paths.push(val.trim());
        }
    }
    return paths;
}

/**
 * Determine if a tool mutates its target path (vs read-only).
 */
function isMutatingTool(toolName: string): boolean {
    const mutators = new Set([
        'local_edit', 'local_write', 'local_delete', 'local_rename', 'local_move_files', 'local_mkdir',
        'local_batch_rename', 'local_copy_files', 'local_trash',
        'remote_edit', 'remote_upload', 'remote_delete', 'remote_rename', 'remote_mkdir',
        'upload_files', 'download_files',
        'remote_touch', 'remote_cleanup', 'remote_dedupe', 'remote_versions', 'remote_trash',
        'aeroftp_correct_gen', 'aeroftp_correct_repair',
        'archive_compress', 'archive_decompress',
        'coding_apply_patch', 'coding_checkpoint_restore', 'coding_git_stage', 'coding_git_commit',
    ]);
    return mutators.has(toolName);
}

/**
 * Tools that measure the connection. Each runs alone in its execution level:
 * a transfer running beside the benchmark or the speed test would be measured
 * as well, and two measurements side by side halve each other.
 */
const CONNECTION_MEASUREMENTS = new Set(['aeroftp_benchmark', 'remote_speed']);

/**
 * Build execution levels using topological ordering based on path dependencies.
 * If tool A reads path X and tool B mutates path X, B depends on A (or vice versa).
 * Mutating tools on the same path are serialized, and a connection measurement
 * is serialized against every other call, in the order the model gave.
 */
export function buildExecutionLevels(toolCalls: AgentToolCall[]): ExecutionLevel[] {
    if (toolCalls.length <= 1) {
        return [{ tools: toolCalls }];
    }

    const n = toolCalls.length;
    const indexById = new Map(toolCalls.map((toolCall, index) => [toolCall.id, index]));
    // dependency[i] = set of indices that tool i depends on
    const deps: Set<number>[] = Array.from({ length: n }, () => new Set<number>());

    for (let i = 0; i < n; i++) {
        for (const dependencyId of toolCalls[i].dependsOn || []) {
            const dependencyIndex = indexById.get(dependencyId);
            if (dependencyIndex !== undefined && dependencyIndex !== i) {
                deps[i].add(dependencyIndex);
            }
        }
    }

    // Implicit edges (a write on a shared path, a connection measurement)
    // follow the order the explicit dependencies give, not the list order: a
    // `dependsOn` may point forward, and an edge drawn by list order would then
    // contradict it and close a cycle.
    const rank = explicitOrder(deps, n);
    for (let i = 0; i < n; i++) {
        const pathsI = extractPaths(toolCalls[i].args);
        const iMutates = isMutatingTool(toolCalls[i].toolName);
        const iMeasures = CONNECTION_MEASUREMENTS.has(toolCalls[i].toolName);

        for (let j = 0; j < i; j++) {
            const pathsJ = extractPaths(toolCalls[j].args);
            const jMutates = isMutatingTool(toolCalls[j].toolName);

            const shared = pathsI.some(p => pathsJ.includes(p));
            if ((shared && (iMutates || jMutates)) || iMeasures || CONNECTION_MEASUREMENTS.has(toolCalls[j].toolName)) {
                if (rank[j] < rank[i]) deps[i].add(j);
                else deps[j].add(i);
            }
        }
    }

    // Topological sort into levels (Kahn's algorithm)
    const levels: ExecutionLevel[] = [];
    const completed = new Set<number>();

    while (completed.size < n) {
        const level: number[] = [];
        for (let i = 0; i < n; i++) {
            if (completed.has(i)) continue;
            // Check if all dependencies are completed
            let ready = true;
            for (const dep of deps[i]) {
                if (!completed.has(dep)) {
                    ready = false;
                    break;
                }
            }
            if (ready) level.push(i);
        }

        if (level.length === 0) {
            // Circular dependency fallback: execute remaining sequentially
            for (let i = 0; i < n; i++) {
                if (!completed.has(i)) {
                    levels.push({ tools: [toolCalls[i]] });
                    completed.add(i);
                }
            }
            break;
        }

        levels.push({ tools: level.map(i => toolCalls[i]) });
        for (const i of level) completed.add(i);
    }

    return levels;
}

/**
 * Each call's position in the order its explicit dependencies allow, the list
 * order breaking ties. Calls caught in a cycle of explicit dependencies keep
 * their list order; the levels then run them one by one, as before.
 */
function explicitOrder(deps: Set<number>[], n: number): number[] {
    const rank: number[] = new Array(n).fill(-1);
    let next = 0;
    while (next < n) {
        let picked = -1;
        for (let i = 0; i < n && picked === -1; i++) {
            if (rank[i] === -1 && [...deps[i]].every(d => rank[d] !== -1)) picked = i;
        }
        if (picked === -1) {
            for (let i = 0; i < n; i++) if (rank[i] === -1) rank[i] = next++;
            break;
        }
        rank[picked] = next++;
    }
    return rank;
}

/** PERF-05: max tool calls run concurrently within a single execution level. */
const LEVEL_CONCURRENCY_LIMIT = 6;

/**
 * Run `worker` over `items` with a bounded number of in-flight calls, returning
 * results in input order (like `Promise.allSettled`). A wide level (many
 * path-independent tool calls) drains in capped waves instead of firing every
 * local shell/grep/archive call at once, while still parallelizing up to the cap.
 */
async function settleWithLimit<T>(
    items: T[],
    worker: (item: T) => Promise<ToolOutcome>,
    limit: number,
): Promise<PromiseSettledResult<ToolOutcome>[]> {
    const results: PromiseSettledResult<ToolOutcome>[] = new Array(items.length);
    let cursor = 0;
    const runOne = async (): Promise<void> => {
        for (;;) {
            const index = cursor++;
            if (index >= items.length) return;
            try {
                results[index] = { status: 'fulfilled', value: await worker(items[index]) };
            } catch (reason) {
                results[index] = { status: 'rejected', reason };
            }
        }
    };
    const runners = Array.from({ length: Math.min(limit, items.length) }, () => runOne());
    await Promise.all(runners);
    return results;
}

/**
 * Execute tool calls in pipeline order: parallel within each level, sequential between levels.
 */
export async function executePipeline(
    levels: ExecutionLevel[],
    executor: (tc: AgentToolCall) => Promise<ToolOutcome>,
): Promise<ToolOutcome[]> {
    const allResults: ToolOutcome[] = [];
    const failedToolIds = new Set<string>();

    for (const level of levels) {
        const runnableTools: AgentToolCall[] = [];

        for (const toolCall of level.tools) {
            const blockedBy = (toolCall.dependsOn || []).filter(dependencyId => failedToolIds.has(dependencyId));
            if (blockedBy.length > 0) {
                const reason = `Skipped ${toolCall.toolName}: dependency failed (${blockedBy.join(', ')})`;
                failedToolIds.add(toolCall.id);
                allResults.push(toolFailed(reason));
                continue;
            }

            runnableTools.push(toolCall);
        }

        const settled = await settleWithLimit(runnableTools, executor, LEVEL_CONCURRENCY_LIMIT);
        settled.forEach((result, index) => {
            const toolCall = runnableTools[index];
            const outcome = result.status === 'fulfilled' ? result.value : toolFailed(toolErrorText(result.reason));
            // What waits for a step needs all of it: a batch done in part is not enough.
            if (outcome.status !== 'ok') failedToolIds.add(toolCall.id);
            allResults.push(outcome);
        });
    }

    return allResults;
}
