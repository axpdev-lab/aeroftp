// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import cases from '../../shared/max-tokens-cases.json';
import limits from '../../shared/model-token-limits.json';
import { MODEL_REGISTRY } from '../../types/aiModelRegistry';
import { contextWindowForReply, fitMaxTokens, promptChars, resolveMaxTokens } from './aiChatMaxTokens';

type Case = { name: string; provider: string; base_url: string; model: string; saved?: number; chosen?: boolean; ceiling?: number; general?: number; general_chosen?: boolean; want: number };

describe('the Max Tokens of a request', () => {
    it.each(cases.cases as Case[])('$name', ({ provider, base_url, model, saved, chosen, ceiling, general, general_chosen, want }) => {
        expect(resolveMaxTokens({ providerType: provider, baseUrl: base_url, model, saved, chosen, ceiling, general, generalChosen: general_chosen, preset: 4096 })).toBe(want);
    });

    it.each(cases.fit)('in the context window: $name', ({ max, context, chars, want }) => {
        expect(fitMaxTokens(max, context ?? undefined, chars)).toBe(want);
    });

    it.each([
        ['a catalog window behind a custom address', 'custom', 'qwen-max', 32_768, undefined, undefined],
        ['a user window behind a custom address', 'custom', 'qwen-max', 16_384, undefined, 16_384],
        ['a user window above the catalog behind a custom address', 'custom', 'qwen-max', 65_536, undefined, 65_536],
        ['a server window equal to the catalog', 'custom', 'qwen-max', 32_768, 32_768, 32_768],
        ['a server window behind a custom address', 'custom', 'qwen-max', 65_536, 65_536, 65_536],
        ['no window behind a custom address', 'custom', 'qwen-max', undefined, undefined, undefined],
        ['the catalog window on a named provider', 'openrouter', 'qwen-max', 32_768, undefined, 32_768],
    ])('gives the window for fitMaxTokens: %s', (_, provider, model, context, serverContext, want) => {
        expect(contextWindowForReply(provider, model, context, serverContext)).toBe(want);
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
