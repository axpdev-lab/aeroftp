// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { lookupModelSpec } from '../../types/aiModelRegistry';

// How many tokens a reply may use. The CLI agent answers the same question in
// src-tauri/src/ai_max_tokens.rs: both run src/shared/max-tokens-cases.json, so
// a rule changed on one side only turns the other side's test red.

/** What the settings write until the user sets something else, both in the general
 *  field and on a model whose limit nobody knows. */
const PLACEHOLDER = 4096;

/** The most asked for when the user set nothing. A reply that is not streamed has
 *  ten minutes, and the longest ones the models allow do not fit in them. */
const MAX_UNASKED = 32_000;

/** The least a reply gets when the prompt fills the window by our estimate, which
 *  counts more tokens than there are: refusing here would stop chats that work. */
const MIN_REPLY = 1024;

/** An image has no text to count. The providers count up to about 1600 tokens for
 *  one, which is this many characters at three for a token. */
const IMAGE_CHARS = 4800;

/** What the catalog said of Gemini 2.5 before, as the settings still hold it. */
const wasFilledIn = (model: string, saved: number) => saved === 8192 && /^gemini-2\.5-(flash|pro)$/.test(model);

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
    /** The user wrote it in the model editor. */
    chosen?: boolean;
    /** The output ceiling the provider gave for this model. */
    ceiling?: number;
    /** Max Response Length of the general settings. */
    general?: number;
    /** The user wrote it in the settings. */
    generalChosen?: boolean;
    preset: number;
}

const positive = (value: number | undefined) => (value && value > 0 ? value : undefined);

/** The model first, then the general setting, then the preset. The figure of the
 *  catalog is used by itself only while the user has set neither, and only where a
 *  high maximum is never refused. */
export function resolveMaxTokens(input: MaxTokensInput): number {
    const table = positive(lookupModelSpec(input.model)?.maxTokens);
    const ceiling = positive(input.ceiling);
    // Behind a custom address the same name can be another model with other limits.
    const custom = input.providerType === 'custom';
    const known = Math.min((custom ? undefined : table) ?? Infinity, ceiling ?? Infinity);
    const saved = positive(input.saved);
    // Models saved before the mark was kept have none: there the value has to tell.
    const filledIn = saved === undefined || (!input.chosen && (saved === table || saved === ceiling || wasFilledIn(input.model, saved)
        || ((custom || table === undefined) && saved === PLACEHOLDER)));
    if (!filledIn) return Math.min(saved, known);
    const general = positive(input.general);
    // Settings saved before the mark was kept have none: there the value has to tell.
    const generalChosen = general !== undefined && (!!input.generalChosen || general !== PLACEHOLDER);
    if (!generalChosen && known !== Infinity && countsWrittenTokens(input.providerType, input.baseUrl)) return Math.min(known, MAX_UNASKED);
    return Math.min(general ?? input.preset, known);
}

/** The context window for `fitMaxTokens`. Behind a custom address a catalog
 *  window can belong to another model, while a value the user wrote or a server
 *  value is about this model. */
export function contextWindowForReply(
    providerType: string,
    model: string,
    contextTokens: number | undefined,
    serverContextTokens?: number,
    chosen?: boolean,
): number | undefined {
    if (providerType !== 'custom' || chosen) return contextTokens;
    if (contextTokens && contextTokens === serverContextTokens) return contextTokens;
    return contextTokens === lookupModelSpec(model)?.maxContextTokens ? undefined : contextTokens;
}

/** Leaves room for the prompt: a maximum that does not fit in the context window
 *  beside it is refused. Our estimate alone never leaves less than a short reply. */
export function fitMaxTokens(maxTokens: number, contextTokens: number | undefined, promptChars: number): number {
    if (!contextTokens || contextTokens <= 0) return maxTokens;
    // Three characters for a token: code and JSON take more tokens than prose.
    const room = contextTokens - Math.ceil(promptChars / 3);
    return Math.min(maxTokens, Math.max(room, MIN_REPLY));
}

/** The size of a request. The base64 of an image is not read as text: each one
 *  counts the same, whatever its size. */
export function promptChars(messages: unknown, tools: unknown): number {
    let images = 0;
    const text = JSON.stringify([messages, tools ?? []], (key, value) => {
        if (key !== 'images') return value;
        images += Array.isArray(value) ? value.length : 0;
        return undefined;
    });
    return text.length + images * IMAGE_CHARS;
}
