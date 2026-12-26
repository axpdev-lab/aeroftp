// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { Message } from './aiChatTypes';
import { normalizeCodingPatchResult, summarizeCodingPatchResult } from './aiChatCodingPatch';
import { normalizeCodingCheckpointRestoreResult, summarizeCodingCheckpointRestoreResult } from './aiChatCodingCheckpointRestore';
import { normalizeCodingGitResult, summarizeCodingGitResult } from './aiChatCodingGit';
import { normalizeCodingRunCheckResult, summarizeCodingRunCheckResult, normalizeCodingVerifyResult, summarizeCodingVerifyResult } from './aiChatCodingChecks';
import { normalizeCodingDiagnosticsResult, summarizeCodingDiagnosticsResult } from './aiChatCodingDiagnostics';
import { normalizeCodingGitHistoryResult, summarizeCodingGitHistoryResult } from './aiChatCodingGitHistory';
import { normalizeCodingSearchResult, summarizeCodingSearchResult } from './aiChatCodingSearch';
import { TaskType } from '../../types/ai';
import { computeResponseBuffer } from './aiChatTokenInfo';
import { withToolNote } from './aiChatToolNote';

/** Escape markdown special characters in user-controlled strings (filenames, paths, etc.) */
export function escapeMarkdown(text: string): string {
    return text.replace(/([#*_~`\[\]()>+\-!|\\])/g, '\\$1');
}

// Rate limiter: tracks request timestamps per provider
const rateLimitMap = new Map<string, number[]>();
const RATE_LIMIT_RPM = 20; // max requests per minute per provider

export function checkRateLimit(providerId: string): { allowed: boolean; waitSeconds: number } {
    const now = Date.now();
    const windowMs = 60_000;
    const timestamps = (rateLimitMap.get(providerId) || []).filter(t => now - t < windowMs);
    rateLimitMap.set(providerId, timestamps);
    if (timestamps.length >= RATE_LIMIT_RPM) {
        const oldest = timestamps[0];
        const waitMs = windowMs - (now - oldest);
        return { allowed: false, waitSeconds: Math.ceil(waitMs / 1000) };
    }
    return { allowed: true, waitSeconds: 0 };
}

export function recordRequest(providerId: string) {
    const timestamps = rateLimitMap.get(providerId) || [];
    timestamps.push(Date.now());
    rateLimitMap.set(providerId, timestamps);
}

// Retry with exponential backoff
export async function withRetry<T>(
    fn: () => Promise<T>,
    maxAttempts: number = 3,
    baseDelayMs: number = 1000,
): Promise<T> {
    let lastError: unknown;
    for (let attempt = 0; attempt < maxAttempts; attempt++) {
        try {
            return await fn();
        } catch (error: unknown) {
            lastError = error;
            const errStr = String(error).toLowerCase();
            // Only retry on transient errors (network, rate limit, server errors)
            const isRetryable = errStr.includes('rate limit') ||
                errStr.includes('timeout') ||
                errStr.includes('429') ||
                errStr.includes('500') ||
                errStr.includes('502') ||
                errStr.includes('503') ||
                errStr.includes('network') ||
                errStr.includes('fetch');
            if (!isRetryable || attempt === maxAttempts - 1) throw error;
            const delay = baseDelayMs * Math.pow(2, attempt);
            await new Promise(resolve => setTimeout(resolve, delay));
        }
    }
    throw lastError;
}

/** HTTP statuses where a different endpoint is a real remedy. 404 is here
 *  because a provider answers an unknown model with it, and `formatProviderError`
 *  already maps it to the model-not-found message. */
const FAILOVER_STATUS_CODES = new Set([401, 403, 404, 408, 429, 500, 502, 503, 504, 529]);

/** Phrases that identify an endpoint failure when no status code is present.
 *  Anchored on word boundaries: a bare substring test read the "500" inside
 *  "max_tokens must be <= 5000" as a server error and burned a second call. */
const FAILOVER_MARKERS: RegExp[] = [
    /\btimeout\b/, /\btimed out\b/,
    /\bnetwork\b/, /\bfailed to fetch\b/,
    /\brate limit/, /\boverloaded\b/, /\bcapacity\b/, /\bunavailable\b/,
    /\bunauthorized\b/, /\bforbidden\b/, /\bapi key\b/, /\binvalid key\b/,
    /\bmodel not found\b/, /\bunknown model\b/, /\bunsupported model\b/,
    /\bdoes not exist\b/, /\bnot available\b/,
];

/**
 * Whether a failed request is worth retrying on a different model.
 *
 * The test is whether the failure is a property of the endpoint rather than of
 * the request or of a limit the user set on purpose. A provider that is down,
 * throttling, overloaded, or holding a dead key will answer no better on the
 * second attempt, so a different provider is a real remedy. A blown monthly
 * budget or a cancelled request is the opposite: failing over would spend money
 * the user capped, or resurrect work the user stopped.
 *
 * A status code decides when the message carries one, because the status is the
 * fact and the prose around it is not. Only when there is no status does this
 * fall back to phrase matching, and then on word boundaries.
 */
export function isFailoverWorthy(error: unknown): boolean {
    const err = String(error).toLowerCase();

    // The user's own ceilings and choices: never route around them.
    //
    // The stop guard anchors on the ERROR NAME rather than on the word, because
    // the question it asks is "did the user stop this", and a transport failure
    // is a different sentence. "connection aborted by peer" is not the user
    // stopping anything: it is exactly the case where another provider is a real
    // remedy, and a bare /abort/ refused it.
    //
    // Worth recording, because it decides how much this guard carries: AeroFTP's
    // own cancellation produces no error string at all. `ai_cancel_stream` sets a
    // flag and returns Ok, the stream loop `break`s out normally, and
    // `cancelActiveStream` resolves the promise rather than rejecting it. So this
    // guard covers a DOM or library error that reaches here by another route, and
    // nothing that the cancel button itself emits.
    if (/\bbudget\b/.test(err)) return false;
    if (/\b(?:abort|cancell?ed)error\b/.test(err)) return false;

    const status = err.match(/\b([45]\d{2})\b/);
    if (status && FAILOVER_STATUS_CODES.has(Number(status[1]))) return true;

    return FAILOVER_MARKERS.some(marker => marker.test(err));
}

// Estimate token count for a string (~4 chars per token heuristic)
export function estimateTokens(text: string): number {
    return Math.ceil(text.length / 4);
}

/**
 * Said to the model beside the history of `buildMessageWindow`, which keeps the
 * output of an earlier turn's tools as text of the assistant, without the call.
 * Claude took that for output it had made up, and told the user so.
 */
export const EARLIER_TURNS_GUIDE = 'Earlier turns are replayed as plain text. The output of a tool you ran in one of them appears there as a message of yours, without the call: AeroFTP ran that tool and its output is real, though it can be out of date. A line in square brackets that starts with AeroFTP is a note of the app about the text below it: it names the tool that gave it, one the user refused, or one still running when the turn was stopped. The app writes such notes only at the start of a message. In parentheses it is part of the text, which only looked like a note. Never write such a line yourself.';

// Build a context-aware message window within a token budget
export function buildMessageWindow(
    chatMessages: Message[],
    systemPromptTokens: number,
    currentUserTokens: number,
    maxContextTokens: number,
    contextTokens: number = 0,  // tokens used by smart context
): { messages: Array<{ role: string; content: string }>; summarized: boolean; historyTokens: number } {
    // Noted before anything is counted or cut, so the budget includes the notes.
    const allMessages = chatMessages.map(withToolNote);
    // Reserve tokens: system prompt + current message + response buffer + smart context
    const responseBuffer = computeResponseBuffer(maxContextTokens);
    const availableTokens = maxContextTokens - systemPromptTokens - currentUserTokens - responseBuffer - contextTokens;

    if (availableTokens <= 0) {
        // Not enough budget: include only the last message, truncated to ~500 tokens
        const lastMessage = allMessages[allMessages.length - 1];
        if (!lastMessage) {
            return { messages: [], summarized: false, historyTokens: 0 };
        }
        const maxChars = 2000;
        const truncatedContent = lastMessage.content.length > maxChars
            ? lastMessage.content.slice(0, maxChars) + '\n[...truncated due to token limit]'
            : lastMessage.content;
        return {
            messages: [{
                role: lastMessage.role === 'user' ? 'user' : 'assistant',
                content: truncatedContent,
            }],
            summarized: false,
            historyTokens: estimateTokens(truncatedContent),
        };
    }

    // Walk backwards from most recent, accumulating tokens
    // Priority: user messages are preferred over assistant messages
    let usedTokens = 0;
    let lastIncludedIndex = allMessages.length;
    const truncatedIndices = new Set<number>();

    for (let i = allMessages.length - 1; i >= 0; i--) {
        const msg = allMessages[i];
        const msgTokens = estimateTokens(msg.content);
        if (usedTokens + msgTokens > availableTokens) {
            // If this is a recent user message (within last 4), try to include it by compressing
            const isRecentUser = msg.role === 'user' && (allMessages.length - i) <= 4;
            if (isRecentUser && usedTokens + Math.floor(msgTokens * 0.5) <= availableTokens) {
                // Include truncated version
                lastIncludedIndex = i;
                usedTokens += Math.floor(msgTokens * 0.5);
                truncatedIndices.add(i);
                continue;
            }
            lastIncludedIndex = i + 1;
            break;
        }
        usedTokens += msgTokens;
        lastIncludedIndex = i;
    }

    // If all messages fit, return them as-is
    if (lastIncludedIndex === 0) {
        return {
            messages: allMessages
                .map(m => ({
                    role: m.role === 'user' ? 'user' : 'assistant',
                    content: m.content || (m.role === 'assistant' ? '(tool execution)' : ''),
                }))
                .filter(m => m.content.length > 0),
            summarized: false,
            historyTokens: usedTokens,
        };
    }

    // Some messages were excluded: generate a summary placeholder
    const excludedMessages = allMessages.slice(0, lastIncludedIndex);
    let includedMessages = allMessages.slice(lastIncludedIndex);

    // Guarantee at least the last message is included (truncated if needed)
    if (includedMessages.length === 0 && allMessages.length > 0) {
        const lastMsg = allMessages[allMessages.length - 1];
        const maxChars = Math.max(availableTokens * 4, 200);
        const truncated = {
            ...lastMsg,
            content: lastMsg.content.length > maxChars
                ? lastMsg.content.slice(0, maxChars) + '\n[...truncated]'
                : lastMsg.content,
        };
        includedMessages = [truncated];
    }

    // Build a more informative summary of excluded messages
    const summaryParts: string[] = [];
    const userMsgCount = excludedMessages.filter(m => m.role === 'user').length;
    const assistantMsgCount = excludedMessages.filter(m => m.role === 'assistant').length;
    summaryParts.push(`Earlier conversation (${userMsgCount} user + ${assistantMsgCount} assistant messages)`);

    // Include key user requests from excluded messages
    const userRequests = excludedMessages.filter(m => m.role === 'user');
    if (userRequests.length > 0) {
        summaryParts.push('Key topics discussed:');
        userRequests.slice(-3).forEach(m => {
            const preview = m.content.slice(0, 80) + (m.content.length > 80 ? '...' : '');
            summaryParts.push(`- ${preview}`);
        });
    }

    const summaryText = summaryParts.join('\n');

    const result: Array<{ role: string; content: string }> = [];
    result.push({ role: 'assistant', content: summaryText });

    for (const m of includedMessages) {
        const msgIdx = allMessages.indexOf(m);
        let content = truncatedIndices.has(msgIdx)
            ? m.content.slice(0, Math.floor(m.content.length * 0.5)) + '\n[...truncated]'
            : m.content;
        // Ensure assistant messages are never empty (some models reject empty content)
        if (!content && m.role === 'assistant') content = '(tool execution)';
        if (content) {
            result.push({
                role: m.role === 'user' ? 'user' : 'assistant',
                content,
            });
        }
    }

    // Counted as it is sent: with the summary, and what was cut as it was cut.
    const historyTokens = result.reduce((sum, message) => sum + estimateTokens(message.content), 0);
    return { messages: result, summarized: true, historyTokens };
}

// Detect task type from user input for auto-routing
export function detectTaskType(input: string): TaskType {
    // Code generation patterns
    if (/\b(create|write|generate|build|implement|make|add)\b.*\b(function|class|component|code|file|script)\b/i.test(input) ||
        /\b(new|create)\b.*\b(file|folder|directory)\b/i.test(input)) {
        return 'code_generation';
    }

    // Code review patterns
    if (/\b(review|refactor|improve|optimize|fix|debug|check)\b.*\b(code|function|class|file)\b/i.test(input) ||
        /\bwhat('s| is)\b.*\b(wrong|issue|bug|problem)\b/i.test(input)) {
        return 'code_review';
    }

    // File analysis patterns
    if (/\b(read|show|display|analyze|explain|what)\b.*\b(file|content|code)\b/i.test(input) ||
        /\b(list|show|display)\b.*\b(files|folders|directory)\b/i.test(input)) {
        return 'file_analysis';
    }

    // Terminal command patterns
    if (/\b(run|execute|terminal|command|shell|bash|npm|git|chmod)\b/i.test(input) ||
        /\b(how to|how do i)\b.*\b(install|run|start|build)\b/i.test(input)) {
        return 'terminal_command';
    }

    // Quick answer patterns
    if (/^(what|how|why|when|where|who|is|are|can|could|would|should)\b/i.test(input) &&
        input.length < 100) {
        return 'quick_answer';
    }

    return 'general';
}

/** Parse multiple TOOL:/ARGS: blocks from AI response content */
export function parseToolCalls(content: string): Array<{ tool: string; args: Record<string, unknown> }> {
    const results: Array<{ tool: string; args: Record<string, unknown> }> = [];
    // Strip code fences and inline code before parsing to avoid matching examples in documentation
    const stripped = content.replace(/```[\s\S]*?```/g, '').replace(/`[^`]+`/g, '');
    // Use ^ anchor with multiline flag to only match TOOL: at the start of a line
    const toolRegex = /^TOOL:\s*(\w+)/gim;
    let match;
    while ((match = toolRegex.exec(stripped)) !== null) {
        const toolName = match[1];
        // Look for ARGS: after this match position (use stripped text since indices are relative to it)
        const afterMatch = stripped.slice(match.index + match[0].length);
        const argsMatch = afterMatch.match(/^\s*\n?\s*ARGS:\s*/i);
        let args: Record<string, unknown> = {};
        if (argsMatch) {
            const jsonStart = match.index + match[0].length + argsMatch.index! + argsMatch[0].length;
            const remaining = stripped.slice(jsonStart);
            // Brace-counting JSON extraction
            if (remaining.startsWith('{')) {
                let depth = 0;
                let endIdx = 0;
                for (let i = 0; i < remaining.length; i++) {
                    if (remaining[i] === '{') depth++;
                    else if (remaining[i] === '}') {
                        depth--;
                        if (depth === 0) { endIdx = i + 1; break; }
                    }
                }
                if (endIdx > 0) {
                    try {
                        args = JSON.parse(remaining.slice(0, endIdx));
                    } catch { /* ignore parse error, keep empty args */ }
                }
            }
        }
        results.push({ tool: toolName, args });
    }
    return results;
}

// Format tool result for display
/** Upper bound on profile lines, so an enormous vault still fits the context. */
const SERVER_LIST_MAX_LINES = 400;

/** A profile field on one bounded line: names and hosts are user data, and a
 *  line break in one must not start what reads as another profile. */
function serverField(value: unknown, max = 120): string {
    const text = String(value).replace(/\s+/g, ' ').trim();
    return text.length > max ? `${text.slice(0, max)}...` : text;
}

function formatServerList(r: Record<string, unknown>): string {
    const servers = r.servers as Array<Record<string, unknown>>;
    const offset = typeof r.offset === 'number' ? r.offset : 0;
    // `count` is the size of this page; `total_matched` is how many there are.
    const total = typeof r.total_matched === 'number' ? r.total_matched : offset + servers.length;
    const shown = servers.slice(0, SERVER_LIST_MAX_LINES);
    const lines = shown.map(s => {
        const protocol = serverField(s.protocolClass ?? s.protocol ?? '?', 24);
        const host = s.host ? serverField(s.host) : '-';
        return `- ${serverField(s.name ?? '(unnamed)')} | ${protocol} | ${host} | ${serverField(s.id ?? '', 64)}`;
    });
    const first = shown.length === 0 ? 0 : offset + 1;
    const last = offset + shown.length;
    const header = `**${total} saved servers** (showing ${first}-${last}; name | protocol | host | id)`;
    const out = [header, ...lines];
    if (shown.length > 0 && last < total) {
        out.push(
            `_${total - last} more not shown: call server_list_saved again with offset=${last}, or narrow it with name_contains / protocol._`,
        );
    }
    return out.join('\n');
}

/** Every item is an object with a string `name` or `path`: the shape the
 *  listing and search formatters print. */
function everyItemNamed(items: unknown[]): boolean {
    return items.every(item => {
        if (!item || typeof item !== 'object') return false;
        const o = item as Record<string, unknown>;
        return typeof o.name === 'string' || typeof o.path === 'string';
    });
}

/** The community benchmark report (schema v1) as a compact table: one row per
 *  measured operation and size, then the errors. The raw runs and the
 *  environment block stay out, so a standard or deep report fits the model's
 *  context instead of being cut by the catch-all cap. */
function formatBenchmarkReport(r: Record<string, unknown>): string {
    const mib = (bytes: unknown) => typeof bytes === 'number' && bytes > 0 ? `${(bytes / 1048576).toFixed(bytes % 1048576 ? 2 : 0)} MiB` : '';
    const num = (v: unknown, digits = 1) => typeof v === 'number' ? v.toFixed(digits) : '-';
    const lines: string[] = [];
    lines.push(`**Benchmark ${String(r.level ?? '')}**: ${String(r.service ?? '')} over ${String(r.access ?? '')}${r.mode ? ` (${String(r.mode)})` : ''}`);
    lines.push('| operation | size | runs | Mbps p50 | latency p50 ms | files/s | fatal |');
    lines.push('|---|---|---|---|---|---|---|');
    for (const item of r.results as Array<Record<string, unknown>>) {
        const throughput = item.throughput_mbps as Record<string, unknown> | undefined;
        const latency = item.latency_ms as Record<string, unknown> | undefined;
        const errors = item.errors as Record<string, unknown> | undefined;
        const size = item.file_count != null ? `${String(item.file_count)} x ${mib(item.payload_size_bytes) || '-'}` : (mib(item.payload_size_bytes) || '-');
        lines.push(`| ${String(item.operation)} | ${size} | ${String(item.runs ?? '-')} | ${num(throughput?.p50)} | ${num(latency?.p50)} | ${num(item.files_per_second)} | ${String(errors?.fatal ?? 0)} |`);
    }
    const summary = r.summary as Record<string, unknown> | undefined;
    if (summary) {
        lines.push(`\nTotal: ${String(summary.total_runs ?? 0)} runs, ${mib(summary.total_bytes_transferred) || '0 MiB'}, ${num(Number(summary.total_duration_ms ?? 0) / 1000)} s`);
        const errs = Array.isArray(summary.errors) ? summary.errors as string[] : [];
        if (errs.length) {
            lines.push(`\n**Notes and errors (${errs.length}):**`);
            errs.forEach(e => lines.push(`  - ${escapeMarkdown(String(e))}`));
        }
    }
    // What the figures measure, e.g. a local bridge instead of the service (#368).
    const notes = Array.isArray(r.notes) ? r.notes as string[] : [];
    notes.forEach(note => lines.push(`\n**Note:** ${escapeMarkdown(String(note))}`));
    lines.push(`\nReport id \`${String(r.report_id ?? '')}\`, schema v1, anonymized.`);
    return lines.join('\n');
}

/** How many names a sync preview lists among those it could not compare. */
const SYNC_PREVIEW_NAMES_SHOWN = 20;

export function formatToolResult(_toolName: string, result: unknown): string {
    if (result && typeof result === 'object') {
        const r = result as Record<string, unknown>;
        if (_toolName === 'aeroftp_benchmark' && r.schema_version === 1 && Array.isArray(r.results)) {
            return formatBenchmarkReport(r);
        }
        // Saved server profiles (server_list_saved / aeroftp_list_servers). One
        // compact line per profile: the full JSON of a large vault (96 profiles,
        // about 34 KB) went through the catch-all cap below, and the model only
        // ever saw the first fifth of the list.
        // When the capabilities were asked for, the compact lines would drop
        // them: keep the JSON (the catch-all cap below says if it was cut).
        if (Array.isArray(r.servers) && r.capabilities_included !== true) {
            return formatServerList(r);
        }
        // List results (remote_list, local_list) and the flat remote_tree, whose
        // entries carry `path` instead of `name`. A result whose entries have
        // neither (a trash listing, a plugin's own shape) is not a listing and
        // goes to the JSON below: printed as one, every line read `undefined`.
        if (Array.isArray(r.entries) && everyItemNamed(r.entries)) {
            const entries = r.entries as Array<{ name?: string; path?: string; is_dir: boolean; size?: number }>;
            const lines = entries.map(e => `${e.is_dir ? '/' : ' '} ${e.name ?? e.path}${e.is_dir || e.size == null ? '' : ` (${e.size} bytes)`}`);
            let output = lines.join('\n');
            if (r.truncated) output += r.total != null ? `\n_...truncated (${r.total} total)_` : '\n_...truncated_';
            return `\`\`\`\n${output}\n\`\`\``;
        }
        // Read results
        if (typeof r.content === 'string') {
            let output = r.content as string;
            // remote_head / remote_tail report `total_size`, the reads `size`.
            const size = r.size ?? r.total_size;
            if (r.truncated) output += size != null ? `\n\n_...truncated (${size} bytes total)_` : '\n\n_...truncated_';
            return `\`\`\`\n${output}\n\`\`\``;
        }
        // Sync preview results
        if (r.synced !== undefined) {
            const lines: string[] = [];
            lines.push(`**Local:** ${r.local_files} files | **Remote:** ${r.remote_files} files | **Identical:** ${r.identical}`);
            if (r.synced) {
                lines.push('\n**Folders are in sync.**');
            } else {
                const onlyLocal = r.only_local as Array<{ name: string; size: number }>;
                const onlyRemote = r.only_remote as Array<{ name: string; size: number }>;
                const sizeDiff = r.size_different as Array<{ name: string; local_size: number; remote_size: number }>;
                if (onlyLocal?.length) {
                    lines.push(`\n**Only local** (${onlyLocal.length}):`);
                    onlyLocal.forEach(f => lines.push(`  + ${escapeMarkdown(f.name)} (${f.size} bytes)`));
                }
                if (onlyRemote?.length) {
                    lines.push(`\n**Only remote** (${onlyRemote.length}):`);
                    onlyRemote.forEach(f => lines.push(`  - ${escapeMarkdown(f.name)} (${f.size} bytes)`));
                }
                if (sizeDiff?.length) {
                    lines.push(`\n**Size differs** (${sizeDiff.length}):`);
                    sizeDiff.forEach(f => lines.push(`  ~ ${escapeMarkdown(f.name)} (local: ${f.local_size}, remote: ${f.remote_size})`));
                }
                // Entries the preview could not compare: a listed name that is
                // not one file name of this folder, and the protected entries
                // the path policy keeps out. Without them a preview whose
                // comparable files all match read as complete.
                const notCompared = Array.isArray(r.not_compared) ? (r.not_compared as string[]) : [];
                const protectedSkipped = typeof r.protected_skipped === 'number' ? r.protected_skipped : 0;
                if (notCompared.length) {
                    lines.push(`\n**Not compared** (${notCompared.length}), names this folder cannot hold:`);
                    notCompared
                        .slice(0, SYNC_PREVIEW_NAMES_SHOWN)
                        .forEach(name => lines.push(`  ? ${escapeMarkdown(name)}`));
                    if (notCompared.length > SYNC_PREVIEW_NAMES_SHOWN) {
                        lines.push(`  ... +${notCompared.length - SYNC_PREVIEW_NAMES_SHOWN} more`);
                    }
                }
                if (protectedSkipped > 0) {
                    lines.push(`\n**Protected entries left out:** ${protectedSkipped}`);
                }
                if (notCompared.length || protectedSkipped > 0) {
                    lines.push('\n_The comparison is incomplete: the entries above were not compared._');
                }
            }
            return lines.join('\n');
        }
        // Batch upload/download results
        if (typeof r.uploaded === 'number' || typeof r.downloaded === 'number') {
            const count = (r.uploaded ?? r.downloaded) as number;
            const action = r.uploaded !== undefined ? 'Uploaded' : 'Downloaded';
            const files = r.files as string[] | undefined;
            const errors = r.errors as Array<{ file: string; error: string }> | undefined;
            const lines: string[] = [];
            lines.push(`**${action} ${count} file(s)**`);
            if (files?.length) lines.push(files.map(f => `  + ${escapeMarkdown(f)}`).join('\n'));
            if (errors?.length) {
                lines.push(`\n**Failed (${errors.length}):**`);
                errors.forEach(e => lines.push(`  - ${escapeMarkdown(e.file)}: ${escapeMarkdown(e.error)}`));
            }
            return lines.join('\n');
        }
        if (r.plan_kind === 'transfer' && Array.isArray(r.operations)) {
            const warnings = Array.isArray(r.warnings) ? r.warnings as string[] : [];
            const lines: string[] = [];
            lines.push(`**Transfer plan ready**`);
            lines.push(`Direction: ${String(r.direction)}`);
            lines.push(`Sources: ${String(r.source_count ?? 0)}`);
            lines.push(`Operations: ${String(r.operation_count ?? 0)}`);
            lines.push(`Destination: \`${String(r.destination ?? '')}\``);
            if (warnings.length > 0) {
                lines.push(`\n**Warnings (${warnings.length}):**`);
                warnings.forEach(w => lines.push(`  - ${escapeMarkdown(w)}`));
            }
            lines.push('\nReview the plan card below before execution.');
            return lines.join('\n');
        }
        const patchResult = normalizeCodingPatchResult(r);
        if (patchResult) {
            return summarizeCodingPatchResult(patchResult);
        }
        const checkpointRestoreResult = normalizeCodingCheckpointRestoreResult(r);
        if (checkpointRestoreResult) {
            return summarizeCodingCheckpointRestoreResult(checkpointRestoreResult);
        }
        const codingGitResult = normalizeCodingGitResult(_toolName, r);
        if (codingGitResult) {
            return summarizeCodingGitResult(_toolName, codingGitResult);
        }
        if (_toolName === 'coding_run_checks') {
            const runCheckResult = normalizeCodingRunCheckResult(r);
            if (runCheckResult) {
                return summarizeCodingRunCheckResult(runCheckResult);
            }
        }
        if (_toolName === 'coding_git_log' || _toolName === 'coding_git_show') {
            const historyResult = normalizeCodingGitHistoryResult(_toolName, r);
            if (historyResult) {
                return summarizeCodingGitHistoryResult(_toolName, historyResult);
            }
        }
        if (_toolName === 'coding_verify') {
            const verifyResult = normalizeCodingVerifyResult(r);
            if (verifyResult) {
                return summarizeCodingVerifyResult(verifyResult);
            }
        }
        if (_toolName === 'coding_diagnostics') {
            const diagnosticsResult = normalizeCodingDiagnosticsResult(r);
            if (diagnosticsResult) {
                return summarizeCodingDiagnosticsResult(diagnosticsResult);
            }
        }
        if (_toolName === 'coding_search') {
            const searchResult = normalizeCodingSearchResult(r);
            if (searchResult) {
                return summarizeCodingSearchResult(searchResult);
            }
        }
        // Edit results
        if (r.replaced !== undefined) {
            return r.success
                ? `**Replaced ${r.replaced} occurrence(s)** in \`${(r.message as string | undefined)?.split(' in ').pop() || 'file'}\``
                : String(r.message || 'String not found in file');
        }
        // Batch move/copy/trash results (moved/copied/trashed + files + errors)
        if (typeof r.moved === 'number' || typeof r.copied === 'number' || typeof r.trashed === 'number') {
            const count = (r.moved ?? r.copied ?? r.trashed) as number;
            const action = r.moved !== undefined ? 'Moved' : r.copied !== undefined ? 'Copied' : 'Trashed';
            const files = r.files as string[] | undefined;
            const errors = r.errors as Array<{ file: string; error: string }> | undefined;
            const lines: string[] = [];
            lines.push(`**${action} ${count}/${r.total} file(s)**`);
            if (files?.length) lines.push(files.map(f => `  + ${escapeMarkdown(f)}`).join('\n'));
            if (errors?.length) {
                lines.push(`\n**Failed (${errors.length}):**`);
                errors.forEach(e => lines.push(`  - ${escapeMarkdown(e.file)}: ${escapeMarkdown(e.error)}`));
            }
            return lines.join('\n');
        }
        // Batch rename results
        if (typeof r.renamed === 'number' && Array.isArray(r.renames)) {
            const renames = r.renames as Array<{ from: string; to: string }>;
            const errors = r.errors as Array<{ file: string; error: string }> | undefined;
            const lines: string[] = [];
            lines.push(`**Renamed ${r.renamed}/${r.total} file(s)**`);
            if (renames.length) lines.push(renames.map(re => `  ${escapeMarkdown(re.from)} → ${escapeMarkdown(re.to)}`).join('\n'));
            if (errors?.length) {
                lines.push(`\n**Failed (${errors.length}):**`);
                errors.forEach(e => lines.push(`  - ${escapeMarkdown(e.file)}: ${escapeMarkdown(e.error)}`));
            }
            return lines.join('\n');
        }
        // File info results
        if (r.is_file !== undefined && r.name) {
            const lines: string[] = [];
            lines.push(`**${escapeMarkdown(String(r.name))}**: ${r.is_dir ? 'Directory' : `${r.size} bytes`}`);
            if (r.mime_type) lines.push(`Type: ${r.mime_type}`);
            if (r.permissions_octal) lines.push(`Permissions: ${r.permissions_octal}`);
            if (r.readonly) lines.push('Read-only');
            if (r.is_symlink) lines.push('Symlink');
            return lines.join(' | ');
        }
        // Disk usage results
        if (r.total_human && r.file_count !== undefined) {
            return `**${r.total_human}**: ${r.file_count} files, ${r.dir_count} dirs\n\`${r.path}\``;
        }
        // Find duplicates results
        if (r.duplicates && Array.isArray(r.duplicates)) {
            const dupes = r.duplicates as Array<{ hash: string; size: number; count: number; files: string[] }>;
            const lines: string[] = [];
            lines.push(`**${r.groups} duplicate group(s)**: ${r.total_wasted_human} wasted`);
            for (const g of dupes.slice(0, 10)) {
                lines.push(`\n${g.count}x (${g.size} bytes):`);
                g.files.forEach(f => lines.push(`  - ${escapeMarkdown(f)}`));
            }
            return lines.join('\n');
        }
        // RAG index results
        if (r.files_count !== undefined && r.extensions) {
            const exts = Object.entries(r.extensions as Record<string, number>)
                .sort(([, a], [, b]) => b - a).slice(0, 5)
                .map(([ext, count]) => `${ext}: ${count}`).join(', ');
            return `**Indexed ${r.files_count} files** (${r.dirs_count} dirs)\nExtensions: ${exts}`;
        }
        // RAG search results
        if (r.matches && Array.isArray(r.matches) && r.files_scanned !== undefined) {
            const matches = r.matches as Array<{ path: string; line: number; context: string }>;
            if (matches.length === 0) return `No matches for "${r.query}" (${r.files_scanned} files scanned)`;
            const lines: string[] = [];
            lines.push(`**${matches.length} match(es)** for "${r.query}" (${r.files_scanned} files scanned)`);
            for (const m of matches.slice(0, 20)) {
                lines.push(`  \`${m.path}:${m.line}\`: ${m.context}`);
            }
            return lines.join('\n');
        }
        // Hash file results
        if (r.hash && r.algorithm) {
            return `**${(r.algorithm as string).toUpperCase()}** \`${r.hash}\`\n\`${r.path}\``;
        }
        // Grep results (local_grep)
        if (r.total_matches !== undefined && r.files_searched !== undefined && Array.isArray(r.matches)) {
            const matches = r.matches as Array<{ file: string; line_number: number; line: string; context_before?: string[]; context_after?: string[] }>;
            if (matches.length === 0) return `No matches for \`${r.pattern}\` (${r.files_searched} files searched)`;
            const lines: string[] = [];
            lines.push(`**${r.total_matches} match(es)** in ${r.files_searched} files for \`${r.pattern}\``);
            for (const m of matches.slice(0, 30)) {
                lines.push(`  \`${m.file}:${m.line_number}\`: ${m.line}`);
            }
            if (matches.length > 30) lines.push(`  _...and ${matches.length - 30} more_`);
            return lines.join('\n');
        }
        // Head/tail results (local_head, local_tail)
        if (r.lines_read !== undefined && r.total_lines !== undefined && typeof r.content === 'string') {
            const label = r.file_name ? ` of \`${r.file_name}\`` : '';
            return `**${r.lines_read}/${r.total_lines} lines**${label}\n\`\`\`\n${r.content}\n\`\`\``;
        }
        // Stat batch results (local_stat_batch)
        if (r.files && Array.isArray(r.files) && r.total !== undefined && (r.files as Array<Record<string, unknown>>)[0]?.size_human !== undefined) {
            const files = r.files as Array<{ path: string; name: string; size_human?: string; modified?: string; is_file?: boolean; is_dir?: boolean; permissions?: string; exists: boolean }>;
            const lines: string[] = [];
            lines.push(`**${r.total} path(s)**`);
            for (const f of files) {
                if (!f.exists) {
                    lines.push(`  \u2717 \`${f.name}\`: not found`);
                } else {
                    const type_ = f.is_dir ? 'dir' : 'file';
                    lines.push(`  \`${f.name}\`: ${f.size_human || '0 B'} | ${type_} | ${f.permissions || ''} | ${f.modified || ''}`);
                }
            }
            return lines.join('\n');
        }
        // Diff results (local_diff)
        if (r.diff !== undefined && r.stats) {
            const stats = r.stats as { additions: number; deletions: number; file_a: string; file_b: string };
            if (r.identical) {
                return `**Files are identical:** \`${stats.file_a}\` = \`${stats.file_b}\``;
            }
            return `**+${stats.additions}/-${stats.deletions}** \`${stats.file_a}\` vs \`${stats.file_b}\`\n\`\`\`diff\n${r.diff}\n\`\`\``;
        }
        // Tree results (local_tree)
        if (typeof r.tree === 'string' && r.stats) {
            const stats = r.stats as { files: number; dirs: number; total_size_human: string };
            const truncNote = r.truncated ? ' _(truncated)_' : '';
            return `**${stats.files} files, ${stats.dirs} dirs** (${stats.total_size_human})${truncNote}\n\`\`\`\n${r.tree}\n\`\`\``;
        }
        // Shell execute results (shell_execute)
        if (r.exit_code !== undefined && (r.stdout !== undefined || r.stderr !== undefined)) {
            const lines: string[] = [];
            const cmd = r.command ? `\`${r.command}\`` : 'command';
            if (r.timed_out) {
                lines.push(`**${cmd}**: timed out`);
            } else {
                lines.push(`**${cmd}**: exit code ${r.exit_code}`);
            }
            const stdout = (r.stdout as string || '').trim();
            const stderr = (r.stderr as string || '').trim();
            if (stdout) {
                lines.push('```');
                lines.push(stdout);
                lines.push('```');
            }
            if (stderr) {
                lines.push(`**stderr:**\n\`\`\`\n${stderr}\n\`\`\``);
            }
            if (!stdout && !stderr && !r.timed_out) {
                lines.push('_(no output)_');
            }
            return lines.join('\n');
        }
        // Clipboard results
        if (r.length !== undefined && typeof r.content === 'string' && r.success) {
            const preview = (r.content as string).length > 500
                ? (r.content as string).slice(0, 500) + '...'
                : r.content as string;
            return `**Clipboard** (${r.length} chars)\n\`\`\`\n${preview}\n\`\`\``;
        }
        // Success message
        if (r.message) return String(r.message);
        // Search results (local_search returns name, is_dir, size). The
        // benchmark report also has a `results` array, of measurements: printed
        // as search hits it reached the model as two lines of `undefined`.
        if (Array.isArray(r.results) && everyItemNamed(r.results)) {
            const results = r.results as Array<{ name: string; path?: string; is_dir: boolean; size?: number }>;
            if (results.length === 0) return 'No results found.';
            const lines = results.map(e => {
                const display = e.path || e.name;
                return `${e.is_dir ? '/' : ' '} ${display}${!e.is_dir && e.size != null ? ` (${e.size} bytes)` : ''}`;
            });
            let output = lines.join('\n');
            // TOOLS-04: surface the real match count and a truncation note.
            if (r.truncated) output += `\n_...truncated (${r.total} total)_`;
            return `\`\`\`\n${output}\n\`\`\``;
        }
    }
    // TOOLS-05: bound the catch-all serialization so an unrecognized large tool
    // result cannot inject unbounded JSON into the conversation context.
    const serialized = JSON.stringify(result, null, 2);
    const CATCH_ALL_CAP = 8192;
    if (serialized.length > CATCH_ALL_CAP) {
        return `\`\`\`json\n${serialized.slice(0, CATCH_ALL_CAP)}\n\`\`\`\n_...truncated: only the first ${CATCH_ALL_CAP} of ${serialized.length} characters are shown here; the rest of this result was NOT shown, so do not treat it as complete._`;
    }
    return `\`\`\`json\n${serialized}\n\`\`\``;
}

/**
 * Parse a raw AI provider error into a user-friendly message + hint.
 * Extracts HTTP status code, provider error message, and selects an i18n hint.
 * Used by both streaming and non-streaming error handlers.
 */
export function formatProviderError(
    rawErr: string,
    t: (key: string) => string,
): string {
    let httpCode = 0;
    let friendlyMsg = '';

    // Extract HTTP status code
    const httpCodeMatch = rawErr.match(/HTTP (\d{3})/);
    if (httpCodeMatch) httpCode = parseInt(httpCodeMatch[1], 10);

    // Try to extract human-readable message from JSON error body
    const jsonMatch = rawErr.match(/\{[\s\S]*\}/);
    if (jsonMatch) {
        try {
            const parsed = JSON.parse(jsonMatch[0]);
            if (parsed?.error?.code && !httpCode) httpCode = parseInt(String(parsed.error.code), 10) || 0;

            // Extract the most useful message: check metadata.raw first (OpenRouter),
            // then error.message, then top-level message
            const metadataRaw = parsed?.error?.metadata?.raw;
            const errorMessage = parsed?.error?.message;
            const topMessage = parsed?.message;
            const statusMsg = parsed?.error?.status;

            if (metadataRaw && typeof metadataRaw === 'string') {
                friendlyMsg = metadataRaw;
            } else if (errorMessage && errorMessage !== 'Provider returned error') {
                friendlyMsg = errorMessage;
            } else if (topMessage) {
                friendlyMsg = topMessage;
            } else if (statusMsg) {
                friendlyMsg = statusMsg;
            } else if (errorMessage) {
                friendlyMsg = errorMessage;
            }
        } catch { /* keep empty: fallback below */ }
    }

    // Fallback: use raw error without JSON blob
    if (!friendlyMsg) {
        friendlyMsg = rawErr.replace(/\s*[\--]\s*\{[\s\S]*\}/, '').trim() || rawErr;
    }

    // String(error) starts with "Error: ", which the reply below writes already.
    friendlyMsg = friendlyMsg.replace(/^(?:Error: )+/, '');

    // Sanitize file paths
    friendlyMsg = friendlyMsg.replace(/\/[\w\/./-]+/g, '[path]').replace(/\\[\w\\.\\-]+/g, '[path]');

    // Select hint based on HTTP status code, then text patterns
    let hint = '';
    const errLower = rawErr.toLowerCase();

    if (errLower.includes('reached its token limit')) {
        // The message already says what to change.
        hint = '';
    } else if (httpCode === 401 || httpCode === 403) {
        hint = t('ai.errorAuth');
    } else if (httpCode === 429) {
        hint = t('ai.errorRateLimit');
    } else if (httpCode === 404) {
        if (errLower.includes('tool use') || errLower.includes('tool_use') || errLower.includes('function calling')) {
            hint = t('ai.errorToolUse');
        } else {
            hint = t('ai.errorModelNotFound');
        }
    } else if (httpCode === 500 || httpCode === 502) {
        hint = t('ai.errorServerError');
    } else if (httpCode === 503) {
        hint = t('ai.errorServiceUnavailable');
    } else if (httpCode === 504) {
        hint = t('ai.errorTimeout');
    } else if (errLower.includes('tool use') || errLower.includes('tool_use') || errLower.includes('function calling') || errLower.includes('tools are not supported') || errLower.includes('does not support tools') || errLower.includes('does not support function')) {
        hint = t('ai.errorToolUse');
    } else if (errLower.includes('tool') && (errLower.includes('not supported') || errLower.includes('not available'))) {
        hint = t('ai.errorToolUse');
    } else if (errLower.includes('unauthorized') || errLower.includes('auth')) {
        hint = t('ai.errorAuth');
    } else if (errLower.includes('quota') || errLower.includes('rate limit')) {
        hint = t('ai.errorRateLimit');
    } else if (errLower.includes('stream timeout after')) {
        // Our own limit (aiChatStreamTimeout.ts), not the connection.
        hint = `${t('ai.streamingTimeout.title')}: ${t('ai.streamingTimeout.hint')}`;
    } else if (errLower.includes('network') || errLower.includes('fetch') || errLower.includes('timeout') || errLower.includes('connection') || errLower.includes('stream ended before')) {
        hint = t('ai.errorNetwork');
    } else if (errLower.includes('unavailable') || errLower.includes('503')) {
        hint = t('ai.errorServiceUnavailable');
    } else {
        hint = t('ai.errorDefault');
    }

    // Build HTTP label (e.g. "429: ")
    const codeLabel = httpCode ? `${httpCode}: ` : '';

    return `**Error**: ${codeLabel}${friendlyMsg}${hint && `\n\n${hint}`}`;
}

/**
 * The last chunk of a stream that failed holds the error the command is then
 * rejected with; no other last chunk starts like this.
 */
export function streamFailure(chunk: { content: string; done: boolean }): string | null {
    return chunk.done && chunk.content.startsWith('Error: ') ? chunk.content.slice('Error: '.length) : null;
}

/** What a reply that failed shows: the text that had arrived, then the error. */
export function failedReply(arrived: string, rawErr: string, t: (key: string, params?: Record<string, string>) => string): string {
    const error = formatProviderError(rawErr, t);
    return arrived.trim() ? `${arrived.trimEnd()}\n\n${error}` : error;
}
