// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import cases from '../../shared/max-tokens-cases.json';
import limits from '../../shared/model-token-limits.json';
import { MODEL_REGISTRY } from '../../types/aiModelRegistry';
import { fitMaxTokens, promptChars, resolveMaxTokens } from './aiChatMaxTokens';

type Case = { name: string; provider: string; base_url: string; model: string; saved?: number; ceiling?: number; general?: number; want: number };

describe('the Max Tokens of a request', () => {
    it.each(cases.cases as Case[])('$name', ({ provider, base_url, model, saved, ceiling, general, want }) => {
        expect(resolveMaxTokens({ providerType: provider, baseUrl: base_url, model, saved, ceiling, general, preset: 4096 })).toBe(want);
    });

    it.each(cases.fit)('in the context window: $name', ({ max, context, chars, want }) => {
        expect(fitMaxTokens(max, context ?? undefined, chars)).toBe(want);
    });

    it('does not count an image as text', () => {
        const message = { role: 'user', content: 'look' };
        expect(promptChars([{ ...message, images: [{ data: 'A'.repeat(100_000) }] }], [])).toBe(promptChars([message], undefined));
    });
});

// The CLI agent cannot read the registry of the app: it reads this copy.
it('the limits the CLI reads are the ones of the model registry', () => {
    const registry = Object.fromEntries(Object.entries(MODEL_REGISTRY)
        .map(([name, spec]) => [name, { output: spec.maxTokens, context: spec.maxContextTokens }]));
    expect(limits.models).toEqual(registry);
});
