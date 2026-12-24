// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { lookupModelSpec } from '../../types/aiModelRegistry';

// How many tokens a reply may use. The CLI agent answers the same question in
// src-tauri/src/ai_max_tokens.rs: both run src/shared/max-tokens-cases.json, so
// a rule changed on one side only turns the other side's test red.

/** What the settings write until the user sets something else, both in the general
 *  field and on a model whose limit nobody knows. */
const PLACEHOLDER = 4096;

/** The hosts whose documentation says that a high maximum has no cost of its own:
 *  they count the tokens written. OpenRouter, OpenAI, Kimi and Cerebras hold the
 *  whole maximum against the credit or the rate limit and can refuse the request,
 *  and the other providers do not say. */
const COUNTS_WRITTEN_TOKENS: Record<string, string> = {
    anthropic: 'api.anthropic.com',
    google: 'generativelanguage.googleapis.com',
};

function countsWrittenTokens(providerType: string, baseUrl: string): boolean {
    if (!Object.prototype.hasOwnProperty.call(COUNTS_WRITTEN_TOKENS, providerType)) return false;
    try { return new URL(baseUrl).hostname === COUNTS_WRITTEN_TOKENS[providerType]; } catch { return false; }
}

export interface MaxTokensInput {
    providerType: string;
    baseUrl: string;
    model: string;
    /** Max Tokens as saved on the model. */
    saved?: number;
    /** The output ceiling the provider gave for this model. */
    ceiling?: number;
    /** Max Response Length of the general settings. */
    general?: number;
    preset: number;
}

const positive = (value: number | undefined) => (value && value > 0 ? value : undefined);

/** The model first, then the general setting, then the preset. The figure of the
 *  catalog is used by itself only while the user has set neither, and only where a
 *  high maximum is never refused. */
export function resolveMaxTokens(input: MaxTokensInput): number {
    const table = positive(lookupModelSpec(input.model)?.maxTokens);
    const ceiling = positive(input.ceiling);
    const known = Math.min(table ?? Infinity, ceiling ?? Infinity);
    const saved = positive(input.saved);
    const filledIn = saved === table || saved === ceiling || (table === undefined && saved === PLACEHOLDER);
    if (saved !== undefined && !filledIn) return Math.min(saved, known);
    const general = positive(input.general);
    const chosen = general !== undefined && general !== PLACEHOLDER;
    if (!chosen && known !== Infinity && countsWrittenTokens(input.providerType, input.baseUrl)) return known;
    return Math.min(general ?? input.preset, known);
}

/** Leaves room for the prompt: a maximum that does not fit in the context window
 *  beside it is refused. Never below what was always asked for. */
export function fitMaxTokens(maxTokens: number, contextTokens: number | undefined, promptChars: number): number {
    if (!contextTokens || contextTokens <= 0) return maxTokens;
    // Three characters for a token: code and JSON take more tokens than prose.
    const room = contextTokens - Math.ceil(promptChars / 3);
    return Math.min(maxTokens, Math.max(room, PLACEHOLDER));
}

/** The size of a request without its images, whose base64 is not read as text. */
export function promptChars(messages: unknown, tools: unknown): number {
    return JSON.stringify([messages, tools ?? []], (key, value) => (key === 'images' ? undefined : value)).length;
}
