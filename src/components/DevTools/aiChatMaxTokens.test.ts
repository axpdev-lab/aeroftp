// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import cases from '../../shared/max-tokens-cases.json';
import limits from '../../shared/model-token-limits.json';
import { MODEL_REGISTRY } from '../../types/aiModelRegistry';
import { fitMaxTokens, promptChars, resolveMaxTokens } from './aiChatMaxTokens';

type Case = { name: string; provider: string; base_url: string; model: string; saved?: number; chosen?: boolean; ceiling?: number; general?: number; want: number };

describe('the Max Tokens of a request', () => {
    it.each(cases.cases as Case[])('$name', ({ provider, base_url, model, saved, chosen, ceiling, general, want }) => {
        expect(resolveMaxTokens({ providerType: provider, baseUrl: base_url, model, saved, chosen, ceiling, general, preset: 4096 })).toBe(want);
    });

    it.each(cases.fit)('in the context window: $name', ({ max, context, chars, want }) => {
        expect(fitMaxTokens(max, context ?? undefined, chars)).toBe(want);
    });

    it('counts an image the same whatever its size, and each one', () => {
        const message = { role: 'user', content: 'look' };
        const size = (...images: string[]) => promptChars([{ ...message, images: images.map(data => ({ data })) }], []);
        const none = promptChars([message], undefined);
        expect(size('A'.repeat(100_000))).toBe(size('A'));
        expect(size('A') - none).toBe(4800);
        expect(size('A', 'B') - none).toBe(9600);
    });
});

// The CLI agent cannot read the registry of the app: it reads this copy.
it('the limits the CLI reads are the ones of the model registry', () => {
    const registry = Object.fromEntries(Object.entries(MODEL_REGISTRY)
        .map(([name, spec]) => [name, { output: spec.maxTokens, context: spec.maxContextTokens }]));
    expect(limits.models).toEqual(registry);
});
