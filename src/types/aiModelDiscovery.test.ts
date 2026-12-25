// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import type { AIModel, AIProvider, AISettings } from './ai';
import { normalizeModelCatalog, pickerModels, providerModelSnapshot, reconcileProviderNames, refreshUntouchedModel, resolveProviderModel, withProviderEdit } from './aiModelDiscovery';
import { isModelStudioEndpoint, MODEL_STUDIO_MODELS } from './aiModelStudio';
import { requiresNativeTurn } from '../components/DevTools/aiChatNativeTurn';
import { applyDiscoveredModelDefaults, lookupModelSpec, resolveModelContext } from './aiModelRegistry';

const nvidia = { id: 'n', type: 'nvidia', baseUrl: 'https://integrate.api.nvidia.com/v1' } as AIProvider;
const router = { id: 'r', type: 'openrouter', baseUrl: 'https://openrouter.ai/api/v1' } as AIProvider;
describe('provider capability discovery', () => {
    it('renames only the legacy preset label without changing credentials or endpoint', () => {
        const preset = { ...nvidia, type: 'qwen', name: 'Qwen (Alibaba)' } as AIProvider;
        const customName = { ...preset, name: 'My Singapore account' };
        expect(reconcileProviderNames([preset, customName])).toEqual([{ ...preset, name: 'Alibaba Model Studio' }, customName]);
    });
    it('recognizes all six Model Studio deployments for presets and workspace Custom providers', () => {
        for (const type of ['qwen', 'custom'] as const) {
            const provider = { id: 'a', type, baseUrl: 'https://llm-test.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1' } as AIProvider;
            for (const name of MODEL_STUDIO_MODELS) {
                const model = resolveProviderModel({ name, supportsTools: false }, provider);
                expect(model).toMatchObject({ supportsTools: true, supportsThinking: true, capabilitySource: 'provider' });
                expect(model.supportsVision).toBe(!['qwen3.8-2.4t-a95b', 'deepseek-v4-pro-0813'].includes(name));
                expect(model.nativeCapabilities).toBeUndefined();
                expect(requiresNativeTurn({ provider_type: type, base_url: provider.baseUrl, model: name })).toBe(true);
            }
        }
    });
    it('does not apply the Singapore contract to lookalikes, other regions or unknown models', () => {
        expect(isModelStudioEndpoint('https://dashscope-intl.aliyuncs.com/compatible-mode/v1/')).toBe(true);
        for (const baseUrl of ['https://dashscope-intl.aliyuncs.com.evil.test/compatible-mode/v1', 'http://dashscope-intl.aliyuncs.com/compatible-mode/v1', 'https://user@dashscope-intl.aliyuncs.com/compatible-mode/v1', 'https://dashscope-intl.aliyuncs.com/compatible-mode/v1?route=other', 'https://dashscope-intl.aliyuncs.com:8443/compatible-mode/v1', 'https://llm-test.cn-beijing.maas.aliyuncs.com/compatible-mode/v1', 'https://nested.llm-test.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1']) {
            expect(isModelStudioEndpoint(baseUrl)).toBe(false);
            expect(providerModelSnapshot({ ...nvidia, type: 'custom', baseUrl }, 'kimi-k3')).toBeUndefined();
            expect(requiresNativeTurn({ provider_type: 'custom', base_url: baseUrl, model: 'kimi-k3' })).toBe(false);
        }
        expect(providerModelSnapshot({ ...nvidia, type: 'qwen', baseUrl: 'https://dashscope-intl.aliyuncs.com/compatible-mode/v1' }, 'unknown')).toBeUndefined();
    });
    it('displays both names-only and enriched catalogs and rejects malformed rows', () => {
        expect(normalizeModelCatalog(['vendor/model', { id: 'vendor/other', supportsTools: true }, null, {}, '', { id: 3 }])).toEqual([{ id: 'vendor/model' }, { id: 'vendor/other', supportsTools: true }]);
        expect(normalizeModelCatalog({ data: [] })).toEqual([]);
        expect(normalizeModelCatalog([{ id: 'safe', supportsTools: 'true', maxTokens: -1 }])).toEqual([{ id: 'safe' }]);
    });
    it('corrects guessed NVIDIA flags and differentiates text from vision endpoints', () => {
        for (const [name, vision] of [['nvidia/nemotron-3-ultra-550b-a55b', false], ['z-ai/glm-5.3', false], ['z-ai/glm-5.3-flash', true], ['moonshotai/kimi-k3', true], ['deepseek-ai/deepseek-v4.1-flash', true]] as const) {
            const model = resolveProviderModel({ name, supportsVision: true, supportsTools: false }, nvidia);
            expect(model).toMatchObject({ supportsVision: vision, supportsTools: true, supportsThinking: true, capabilitySource: 'provider' });
            expect(model.nativeCapabilities).toBeUndefined();
        }
    });
    it('reads exact router IDs including free variants from catalog metadata', () => {
        const model = resolveProviderModel({ name: 'new/model:free' }, router, { id: 'new/model:free', supportsTools: true, supportsVision: false, maxContextTokens: 32000 });
        expect(model).toMatchObject({ supportsTools: true, supportsVision: false, supportsThinking: false, maxContextTokens: 32000, capabilitySource: 'provider' });
        expect(resolveProviderModel(model as AIModel, router)).toEqual(model);
    });
    it('never transfers a snapshot to another endpoint, provider, or renamed model', () => {
        const model = resolveProviderModel({ name: 'new/model:free' }, router, { id: 'new/model:free', supportsTools: true });
        for (const [m, p] of [[model, { ...router, baseUrl: 'https://private.example/v1' }], [{ ...model, name: 'different' }, router], [model, { ...router, type: 'custom' }]] as const) {
            const resolved = resolveProviderModel(m as AIModel, p as AIProvider);
            expect(resolved.supportsTools).toBe(false);
            expect(resolved.capabilitySource).toBe('unknown');
        }
        expect(providerModelSnapshot({ ...nvidia, type: 'custom' }, 'moonshotai/kimi-k3')).toBeUndefined();
    });
    it('drops automatic token ceilings when leaving the endpoint that established them', () => {
        const info = { id: 'vendor/model', supportsTools: true, maxContextTokens: 1000000, maxTokens: 2048 };
        const model = resolveProviderModel({ name: info.id }, router, info) as AIModel;
        const moved = resolveProviderModel(model, { ...router, baseUrl: 'https://private.example/v1' });
        expect(moved.maxContextTokens).toBeUndefined();
        expect(resolveModelContext(moved).tokens).toBeLessThan(1000000);
        expect(moved.maxTokens).not.toBe(2048);
        // The mark of a choice goes with the value it was about.
        const chosen = resolveProviderModel({ ...model, maxTokensChosen: true }, { ...router, baseUrl: 'https://private.example/v1' });
        expect(chosen.maxTokensChosen).toBeUndefined();
        const explicit = resolveProviderModel({ name: info.id, maxContextTokens: 16000, maxTokens: 1000 }, router, info) as AIModel;
        expect(resolveProviderModel(explicit, { ...router, baseUrl: 'https://private.example/v1' })).toMatchObject({ maxContextTokens: 16000, maxTokens: 1000 });
    });
    it('retains deliberate capability overrides without turning metadata into hosted features', () => {
        const model = resolveProviderModel({ name: 'moonshotai/kimi-k3', capabilityOverrides: { supportsTools: false } }, nvidia);
        expect(model.supportsTools).toBe(false);
        expect(model.supportsVision).toBe(true);
        expect(model.nativeCapabilities).toBeUndefined();
    });
    it('resets scoped overrides and automatic ceilings between two verified models', () => {
        const original = resolveProviderModel({ name: 'nvidia/nemotron-3-ultra-550b-a55b', capabilityOverrides: { supportsTools: false } }, nvidia) as AIModel;
        expect(resolveProviderModel(original, nvidia).supportsTools).toBe(false);
        const renamed = resolveProviderModel({ ...original, name: 'moonshotai/kimi-k3' }, nvidia);
        expect(renamed).toMatchObject({ supportsTools: true, supportsVision: true, maxContextTokens: 1048576, capabilitySource: 'provider' });
        expect(renamed.capabilityOverrides).toBeUndefined();
        const moved = resolveProviderModel({ ...original, name: 'vendor/model' }, router, { id: 'vendor/model', supportsTools: true, maxContextTokens: 2000000 });
        expect(moved).toMatchObject({ supportsTools: true, maxContextTokens: 2000000 });
        const limited = resolveProviderModel({ ...original, maxContextTokens: 16000, maxTokens: 1000, name: 'moonshotai/kimi-k3' }, nvidia);
        expect(limited).toMatchObject({ maxContextTokens: 16000, maxTokens: 1000 });
    });
    it('resets model overrides between recognized Alibaba workspace endpoints', () => {
        const studio = { ...router, type: 'custom', baseUrl: 'https://first.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1' } as AIProvider;
        const original = resolveProviderModel({ name: 'qwen3.8-flash', capabilityOverrides: { supportsVision: false } }, studio) as AIModel;
        expect(resolveProviderModel(original, studio).supportsVision).toBe(false);
        const moved = resolveProviderModel(original, { ...studio, baseUrl: 'https://second.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1' });
        expect(moved.supportsVision).toBe(true);
        expect(moved.capabilityOverrides).toBeUndefined();
    });
    it('does not interpret availability-only discovery as capabilities', () => {
        expect(providerModelSnapshot(router, 'vendor/new', { id: 'vendor/new' })).toBeUndefined();
        expect(resolveProviderModel({ name: 'unknown/model', supportsTools: false }, nvidia).capabilitySource).toBeUndefined();
    });
    it('clamps explicit token limits to the endpoint without increasing a lower budget', () => {
        const info = { id: 'new/model', supportsTools: true, maxTokens: 8192, maxContextTokens: 32000 };
        expect(resolveProviderModel({ name: info.id, maxTokens: 100000, maxContextTokens: 100000 }, router, info)).toMatchObject({ maxTokens: 8192, maxContextTokens: 32000 });
        expect(resolveProviderModel({ name: info.id, maxTokens: 1000, maxContextTokens: 16000 }, router, info)).toMatchObject({ maxTokens: 1000, maxContextTokens: 16000 });
    });
    it('keeps verified capabilities and overrides while a Base URL edit is being typed', () => {
        const resolved = resolveProviderModel({ name: 'new/model:free' }, router, { id: 'new/model:free', supportsTools: true, supportsVision: false, maxContextTokens: 32000 });
        const model = { ...resolved, id: 'm', providerId: router.id, capabilityOverrides: { supportsVision: true } } as AIModel;
        const settings = { providers: [router], models: [model] } as unknown as AISettings;
        // A typo and then the original URL again, keystroke by keystroke.
        let typed = withProviderEdit(settings, { ...router, baseUrl: 'https://openrouter.ai/api/v' }, false);
        typed = withProviderEdit(typed, router, false);
        expect(typed.models).toEqual(settings.models);
        // Committing the unchanged endpoint keeps the snapshot and the user override.
        expect(withProviderEdit(typed, router, true).models[0]).toMatchObject({
            capabilitySource: 'provider', supportsTools: true, supportsVision: true, maxContextTokens: 32000, capabilityOverrides: { supportsVision: true },
        });
        // Committing a real endpoint change still invalidates them.
        const moved = withProviderEdit(typed, { ...router, baseUrl: 'https://private.example/v1' }, true).models[0];
        expect(moved.capabilityOverrides).toBeUndefined();
        expect(moved.providerCapabilities).toBeUndefined();
    });
});

describe('model picker', () => {
    const catalog = normalizeModelCatalog([{ id: 'chat-a' }, { id: 'chat-b' }, { id: 'voice-a', unfit: true }]);

    it('hides what cannot run AeroAgent and says how many, until asked for all', () => {
        expect(pickerModels(catalog, '', false)).toEqual({ shown: ['chat-a', 'chat-b'], hidden: 1 });
        expect(pickerModels(catalog, '', true).shown).toEqual(['chat-a', 'chat-b', 'voice-a']);
        expect(pickerModels(catalog, ' -A ', true).shown).toEqual(['chat-a', 'voice-a']);
    });

    it('takes the tools of an Ollama model from the server that runs it', () => {
        const provider = { id: 'o', name: 'Ollama', type: 'ollama', baseUrl: 'http://localhost:11434' } as AIProvider;
        const [listed] = normalizeModelCatalog([{ id: 'm:7b', supportsTools: true, supportsVision: false }]);
        expect(resolveProviderModel({ name: 'm:7b' }, provider, listed)).toMatchObject({ supportsTools: true, capabilitySource: 'provider' });
        // An older server lists names only: nothing is claimed.
        expect(providerModelSnapshot(provider, 'm:7b', { id: 'm:7b' })).toBeUndefined();
    });

    describe('Detect on a saved Ollama model', () => {
        const provider = { id: 'o', name: 'Ollama', type: 'ollama', baseUrl: 'http://localhost:11434' } as AIProvider;
        const says = { id: 'm:7b', supportsTools: true, supportsVision: true, supportsThinking: false };
        const start = {
            id: '1', providerId: 'o', name: 'm:7b', maxTokens: 4096, supportsStreaming: true, supportsTools: false,
            supportsVision: false, supportsThinking: false, supportsParallelTools: false, capabilitySource: 'unknown',
        } as AIModel;
        const save = (model: AIModel) => resolveProviderModel(model, provider);

        it('teaches a model nobody has edited, also a second time', () => {
            const learned = refreshUntouchedModel(start, provider, says);
            expect(learned).toMatchObject({ supportsTools: true, supportsVision: true, capabilitySource: 'provider' });
            expect(refreshUntouchedModel(learned, provider, { ...says, supportsTools: false }).supportsTools).toBe(false);
        });

        it.each([
            ['context window', { maxContextTokens: 64000 }], ['context window, marked,', { maxContextTokensChosen: true }], ['tools', { supportsTools: true }], ['streaming', { supportsStreaming: false }],
            ['reply limit, at the starting value,', { maxTokensChosen: true }],
        ])('leaves a model alone whose %s the user has set', (_name, choice) => {
            const chosen = { ...start, ...choice };
            expect(refreshUntouchedModel(chosen, provider, { ...says, supportsTools: false })).toEqual(chosen);
            expect(save(refreshUntouchedModel(chosen, provider, says))).toMatchObject(choice);
        });

        it('keeps what the user sets afterwards, through Save and another Detect', () => {
            const learned = refreshUntouchedModel(start, provider, says);
            const chosen = save({ ...learned, maxContextTokens: 64000, capabilityOverrides: { supportsTools: false, supportsStreaming: false } }) as AIModel;
            expect(chosen).toMatchObject({ maxContextTokens: 64000, supportsTools: false, supportsStreaming: false });
            expect(refreshUntouchedModel(chosen, provider, says)).toEqual(chosen);
        });

        // The registry says no to the tools of the first and yes to those of the second.
        it.each([['llama3.1:8b', true], ['grok-3-mini', false]])('teaches %s, saved from the registry before the server was read', (name, supportsTools) => {
            const old = applyDiscoveredModelDefaults({ id: '1', providerId: 'o', name }) as AIModel;
            expect(old).toMatchObject({ capabilitySource: 'registry', supportsTools: !supportsTools });
            const now = { ...says, id: name, maxContextTokens: 262144, supportsTools };
            const learned = refreshUntouchedModel(old, provider, now);
            expect(learned).toMatchObject({ supportsTools, supportsVision: true, capabilitySource: 'provider' });
            expect(refreshUntouchedModel(learned, provider, { ...now, supportsVision: false }).supportsVision).toBe(false);
            const edited = { ...old, supportsStreaming: false };
            expect(refreshUntouchedModel(edited, provider, now)).toEqual(edited);
        });
    });

    describe.each([
        ['openrouter', router, resolveProviderModel],
        ['neon', { id: 'n', type: 'neon', baseUrl: 'https://br-x.aws.neon.tech/v1' } as AIProvider, refreshUntouchedModel],
    ] as const)('the limits of a %s model when its catalog grows', (_name, provider, refresh) => {
        const says = (maxTokens?: number, maxContextTokens?: number, supportsVision = false) => ({ id: 'v/m', supportsTools: true, supportsVision, maxTokens, maxContextTokens });
        const start = resolveProviderModel({ name: 'v/m' }, provider, says(1000, 32000)) as AIModel;
        const after = (model: AIModel, ...lists: ReturnType<typeof says>[]) => lists.reduce((last, list) => refresh(last, provider, list) as AIModel, model);

        it('follow it, twice in a row, and back down', () => {
            expect(start).toMatchObject({ maxTokens: 1000, maxContextTokens: 32000 });
            expect(after(start, says(8000, 64000))).toMatchObject({ maxTokens: 8000, maxContextTokens: 64000 });
            expect(after(start, says(8000, 64000), says(16000, 128000, true))).toMatchObject({ maxTokens: 16000, maxContextTokens: 128000, supportsVision: true });
            expect(after(start, says(8000, 64000), says(2000, 16000))).toMatchObject({ maxTokens: 2000, maxContextTokens: 16000 });
            // A list that no longer says, and then does.
            expect(after(start, says(), says(8000, 64000))).toMatchObject({ maxContextTokens: 64000 });
        });

        it('are the registry ones while the list does not say, for a name it knows', () => {
            const name = 'claude-opus-5-5';
            const list = (maxTokens?: number, maxContextTokens?: number) => ({ ...says(maxTokens, maxContextTokens), id: name });
            const spec = lookupModelSpec(name)!;
            const known = resolveProviderModel({ name }, provider, list(1000, 32000)) as AIModel;
            const silent = refresh({ ...known, maxTokens: 1000 }, provider, list()) as AIModel;
            expect(silent).toMatchObject({ maxTokens: spec.maxTokens, maxContextTokens: spec.maxContextTokens });
            expect(refresh(silent, provider, list(2000, 64000))).toMatchObject({ maxTokens: 2000, maxContextTokens: 64000 });
        });

        it.each([
            ['a lower one', { maxTokens: 500, maxContextTokens: 16000 }],
            ['the same one, written by hand', { maxTokensChosen: true, maxContextTokensChosen: true }],
        ])('stay where the user put %s', (_which, choice) => {
            const chosen = { ...start, ...choice };
            const { maxTokens, maxContextTokens } = chosen;
            expect(after(chosen, says(8000, 64000), says(16000, 128000))).toMatchObject({ maxTokens, maxContextTokens });
        });
    });

    it('never stores the mark in the saved capabilities', () => {
        const provider = { id: 'n', name: 'Neon', type: 'neon', baseUrl: 'https://br-x.aws.neon.tech/v1' } as AIProvider;
        const snapshot = providerModelSnapshot(provider, 'm', { id: 'm', supportsTools: false, unfit: true });
        expect(snapshot).toMatchObject({ id: 'm', supportsTools: false, providerType: 'neon' });
        expect(snapshot).not.toHaveProperty('unfit');
    });
});
