// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { AIProviderType } from '../../types/ai';

export type MarketplaceCategory = 'flagship' | 'fast' | 'specialized' | 'local' | 'chinese' | 'gateway';

export type ProviderFeature = 'streaming' | 'tools' | 'vision' | 'thinking' | 'search' | 'rag' | 'local';

export interface MarketplaceProvider {
    type: AIProviderType;
    name: string;
    description: string;
    descriptionKey?: string;
    category: MarketplaceCategory;
    features: ProviderFeature[];
    pricingTier: 'free' | 'freemium' | 'paid';
    highlight?: string;
    highlightKey?: string;
}

export const MARKETPLACE_CATEGORIES: { id: MarketplaceCategory | 'all'; i18nKey: string; fallback: string }[] = [
    { id: 'all', i18nKey: 'ai.marketplace.all', fallback: 'All' },
    { id: 'flagship', i18nKey: 'ai.marketplace.flagship', fallback: 'Flagship' },
    { id: 'fast', i18nKey: 'ai.marketplace.fast', fallback: 'Fast Inference' },
    { id: 'specialized', i18nKey: 'ai.marketplace.specialized', fallback: 'Specialized' },
    { id: 'local', i18nKey: 'ai.marketplace.local', fallback: 'Local' },
    { id: 'chinese', i18nKey: 'ai.marketplace.chinese', fallback: 'Chinese' },
    { id: 'gateway', i18nKey: 'ai.marketplace.gateway', fallback: 'Gateway' },
];

// Cards describe the service, never its models: no model names with a version,
// no context sizes, model counts, speeds or price rankings. Providers replace
// their models every few months, and the user sees the current ones by fetching
// the list with their API key.
export const MARKETPLACE_PROVIDERS: MarketplaceProvider[] = [
    // Flagship
    {
        type: 'openai',
        name: 'OpenAI',
        description: 'GPT models for reasoning, code and vision.',
        category: 'flagship',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'paid',
        highlight: 'Reasoning and code',
    },
    {
        type: 'bedrock',
        name: 'Amazon Bedrock',
        description: 'AWS-hosted models with regional API key access. Add your model ID manually.',
        descriptionKey: 'ai.marketplace.bedrockDescription',
        category: 'gateway',
        features: ['streaming'],
        pricingTier: 'paid',
        highlight: 'AWS regional endpoint',
        highlightKey: 'ai.marketplace.bedrockHighlight',
    },
    {
        type: 'anthropic',
        name: 'Anthropic',
        description: 'Claude models for code, analysis and long agent tasks.',
        category: 'flagship',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'paid',
        highlight: 'Code and analysis',
    },
    {
        type: 'google',
        name: 'Google Gemini',
        description: 'Gemini multimodal models. Code execution built-in.',
        category: 'flagship',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'freemium',
        highlight: 'Free tier available',
    },
    // Fast Inference
    {
        type: 'groq',
        name: 'Groq',
        description: 'Ultra-fast inference for open models on LPU chips.',
        category: 'fast',
        features: ['streaming', 'tools'],
        pricingTier: 'freemium',
        highlight: 'LPU inference',
    },
    {
        type: 'together',
        name: 'Together AI',
        description: 'Open-source models at scale through one API.',
        category: 'fast',
        features: ['streaming', 'tools'],
        pricingTier: 'paid',
        highlight: 'Open models',
    },
    {
        type: 'xai',
        name: 'xAI (Grok)',
        description: 'Grok models. Fast and capable.',
        category: 'fast',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'paid',
    },
    // Specialized
    {
        type: 'mistral',
        name: 'Mistral',
        description: 'General, code and vision models from the European AI lab.',
        category: 'specialized',
        features: ['streaming', 'tools', 'vision'],
        pricingTier: 'paid',
        highlight: 'European AI lab',
    },
    {
        type: 'perplexity',
        name: 'Perplexity',
        description: 'Sonar models with built-in web search and citations.',
        category: 'specialized',
        features: ['streaming', 'search'],
        pricingTier: 'paid',
        highlight: 'Built-in web search',
    },
    {
        type: 'cohere',
        name: 'Cohere',
        description: 'Command models with built-in RAG and retrieval capabilities.',
        category: 'specialized',
        features: ['streaming', 'tools', 'rag'],
        pricingTier: 'freemium',
        highlight: 'Built-in RAG',
    },
    // Local
    {
        type: 'ollama',
        name: 'Ollama',
        description: 'Run open-source models locally. Full privacy, no API key.',
        category: 'local',
        features: ['streaming', 'tools', 'vision', 'local'],
        pricingTier: 'free',
        highlight: '100% private & free',
    },
    // Chinese
    {
        type: 'kimi',
        name: 'Kimi (Moonshot)',
        description: "Moonshot's Kimi models for long context and agent tasks. Web search support.",
        category: 'chinese',
        features: ['streaming', 'tools', 'search'],
        pricingTier: 'paid',
        highlight: 'Long context',
    },
    {
        type: 'qwen',
        name: 'Alibaba Model Studio',
        description: 'Alibaba Cloud platform for Qwen, DeepSeek, Kimi and other models. Regional API keys and workspace endpoints.',
        category: 'chinese',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'freemium',
        highlight: 'Multi-model platform',
    },
    {
        type: 'deepseek',
        name: 'DeepSeek',
        description: 'DeepSeek chat and reasoning models. Strong at coding.',
        category: 'chinese',
        features: ['streaming', 'tools', 'thinking'],
        pricingTier: 'paid',
        highlight: 'Reasoning and code',
    },
    // Fast Inference: Tier 3
    {
        type: 'cerebras',
        name: 'Cerebras',
        description: 'Ultra-fast inference for open models on the Wafer-Scale Engine.',
        category: 'fast',
        features: ['streaming', 'tools'],
        pricingTier: 'paid',
        highlight: 'Wafer-scale inference',
    },
    {
        type: 'sambanova',
        name: 'SambaNova',
        description: 'RDU-accelerated inference for open models.',
        category: 'fast',
        features: ['streaming', 'tools'],
        pricingTier: 'freemium',
        highlight: 'RDU inference',
    },
    // Specialized: Tier 3
    {
        type: 'ai21',
        name: 'AI21 Labs',
        description: 'Jamba long-context models. SSM-Transformer hybrid.',
        category: 'specialized',
        features: ['streaming', 'tools'],
        pricingTier: 'paid',
        highlight: 'Long context',
    },
    // Gateway: Tier 3
    {
        type: 'fireworks',
        name: 'Fireworks AI',
        description: 'Optimized inference for open models.',
        category: 'gateway',
        features: ['streaming', 'tools'],
        pricingTier: 'freemium',
        highlight: 'Optimized open models',
    },
    // Flagship: Tier 4 (NVIDIA NIM)
    {
        type: 'nvidia',
        name: 'NVIDIA NIM',
        description: 'NVIDIA-hosted inference for Nemotron and other open models.',
        category: 'flagship',
        features: ['streaming', 'tools', 'vision'],
        pricingTier: 'freemium',
        highlight: 'Free prototyping access',
    },
    // Chinese: Tier 4
    {
        type: 'zai',
        name: 'Z.AI (Zhipu GLM)',
        description: 'GLM models from Z.AI. Bilingual reasoning with strong tool-use.',
        category: 'chinese',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'freemium',
        highlight: 'GLM models',
    },
    // Fast Inference: Tier 4
    {
        type: 'hyperbolic',
        name: 'Hyperbolic',
        description: 'Hosted inference for open models.',
        category: 'fast',
        features: ['streaming', 'tools'],
        pricingTier: 'freemium',
        highlight: 'Open models',
    },
    // Gateway: Tier 4
    {
        type: 'novita',
        name: 'Novita AI',
        description: 'Serverless inference aggregator for open models.',
        category: 'gateway',
        features: ['streaming', 'tools', 'vision'],
        pricingTier: 'freemium',
        highlight: 'Open models',
    },
    // Gateway
    {
        type: 'openrouter',
        name: 'OpenRouter',
        description: 'Models from many providers through a single API. Pay-per-token.',
        category: 'gateway',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'paid',
        highlight: 'One key, many providers',
    },
    {
        type: 'kilo',
        name: 'Kilo (Gateway)',
        description: 'OpenAI-compatible gateway. Free rotating models (Auto Free), plus Anthropic, OpenAI, Mistral and more.',
        category: 'gateway',
        features: ['streaming', 'tools', 'vision'],
        pricingTier: 'freemium',
        highlight: 'Free models, no credits',
    },
    {
        type: 'neon',
        name: 'Neon AI Gateway',
        description: 'Models from many labs through your Neon project. Prepaid credits.',
        category: 'gateway',
        features: ['streaming', 'tools', 'vision', 'thinking'],
        pricingTier: 'paid',
        highlight: 'One token, many labs',
    },
    {
        type: 'custom',
        name: 'Custom',
        description: 'Connect any OpenAI-compatible API endpoint.',
        category: 'gateway',
        features: ['streaming', 'tools'],
        pricingTier: 'free',
        highlight: 'Any endpoint',
    },
];

export const FEATURE_LABELS: Record<ProviderFeature, { i18nKey: string; fallback: string }> = {
    streaming: { i18nKey: 'ai.marketplace.streaming', fallback: 'Streaming' },
    tools: { i18nKey: 'ai.marketplace.tools', fallback: 'Tools' },
    vision: { i18nKey: 'ai.marketplace.vision', fallback: 'Vision' },
    thinking: { i18nKey: 'ai.marketplace.thinking', fallback: 'Thinking' },
    search: { i18nKey: 'ai.marketplace.searchFeature', fallback: 'Web Search' },
    rag: { i18nKey: 'ai.marketplace.rag', fallback: 'RAG' },
    local: { i18nKey: 'ai.marketplace.localFeature', fallback: 'Local' },
};
