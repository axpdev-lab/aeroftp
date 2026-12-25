// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useState, useEffect, useCallback, useRef, useMemo, useLayoutEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { TransferProgressBar } from '../TransferProgressBar';
import { Checkbox } from '../ui/Checkbox';
import { X, Plus, Trash2, Edit2, Check, AlertCircle, ShieldCheck, Shield, Zap, Server, Key, Globe, Cpu, ChevronDown, ChevronRight, Sliders, MessageSquare, Puzzle, Layers, Eye, EyeOff, List } from 'lucide-react';
import type { PluginManifest } from '../../types/plugins';
import { DEFAULT_MACROS } from '../DevTools/aiChatToolMacros';

// The built-in macros keep their English name and description: both go to
// the model in the tool registry. The settings list shows them translated.
// The Ollama family hints guide the model in English; the settings list shows
// them translated, by family id.
const FAMILY_HINT_KEYS: Record<string, string> = {
    'llama3': 'ai.settings.familyHintLlama3',
    'codellama': 'ai.settings.familyHintCodellama',
    'deepseek-coder': 'ai.settings.familyHintDeepseekCoder',
    'qwen': 'ai.settings.familyHintQwen',
    'mistral': 'ai.settings.familyHintMistral',
    'phi': 'ai.settings.familyHintPhi',
    'gemma': 'ai.settings.familyHintGemma',
    'starcoder': 'ai.settings.familyHintStarcoder',
};

const BUILTIN_MACRO_TEXT: Record<string, { name: string; description: string }> = {
    'builtin-backup-edit': { name: 'ai.settings.macroSafeEditName', description: 'ai.settings.macroSafeEditDescription' },
    'builtin-search-read': { name: 'ai.settings.macroFindReadName', description: 'ai.settings.macroFindReadDescription' },
};
import { detectOllamaModelFamily } from '../DevTools/aiProviderProfiles';
import { OllamaGpuMonitor } from '../DevTools/OllamaGpuMonitor';
import { GeminiIcon, OpenAIIcon, AnthropicIcon, XAIIcon, OpenRouterIcon, OllamaIcon, KimiIcon, AlibabaModelStudioIcon, DeepSeekIcon, MistralIcon, GroqIcon, PerplexityIcon, CohereIcon, TogetherIcon, AI21Icon, CerebrasIcon, SambaNovaIcon, FireworksIcon, NvidiaIcon, ZaiIcon, HyperbolicIcon, NovitaIcon, YiIcon, KiloIcon, NeonIcon, BedrockIcon } from '../DevTools/AIIcons';
import { AIProvider, AIModel, AISettings, AIProviderType, PROVIDER_PRESETS, DEFAULT_MODELS, generateId, getDefaultAISettings } from '../../types/ai';
import { logger } from '../../utils/logger';
import './AISettingsPanel.css';
import { onVaultReady, secureGetWithFallback } from '../../utils/secureStorage';
import { ProviderMarketplace } from './ProviderMarketplace';
import { PluginBrowser } from './PluginBrowser';
import { McpServersPanel } from './McpServersPanel';
import { applyDiscoveredModelDefaults, buildSavedModelRecord, getModelCapabilitySource, lookupModelSpec } from '../../types/aiModelRegistry';
import { CAPABILITY_KEYS, DiscoveredModelInfo, normalizeModelCatalog, pickerModels, providerModelSnapshot, reconcileProviderModels, reconcileProviderNames, refreshUntouchedModel, resolveProviderModel, withProviderEdit } from '../../types/aiModelDiscovery';
import { useTranslation } from '../../i18n';
import { AEROAGENT_VERSION } from '../../utils/aeroagentVersion';
import { createTauriListener } from '../../hooks/useTauriListener';
import { useDraggableModal } from '../../hooks/useDraggableModal';
import { useGuardedClose } from '../../hooks/useGuardedClose';
import { GuardedCloseConfirm } from '../GuardedCloseConfirm';
import { AI_SETTINGS_EVENT, AI_SETTINGS_KEY, AI_SETTINGS_OPEN_EVENT, updateAiSettingsBlob } from '../../utils/aiSettingsStore';
import { DirtyApiKeyEdits, mergeAiSettingsDraft } from '../../utils/aiSettingsDraft';

interface AISettingsPanelProps {
    isOpen: boolean;
    onClose: () => void;
}

// Provider type icons
const getProviderIcon = (type: AIProviderType): React.ReactNode => {
    switch (type) {
        case 'google':
            return <GeminiIcon size={16} />;
        case 'openai':
            return <OpenAIIcon size={16} />;
        case 'bedrock':
            return <BedrockIcon size={16} />;
        case 'anthropic':
            return <AnthropicIcon size={16} />;
        case 'xai':
            return <XAIIcon size={16} />;
        case 'openrouter':
            return <OpenRouterIcon size={16} />;
        case 'ollama':
            return <OllamaIcon size={16} />;
        case 'kimi':
            return <KimiIcon size={16} />;
        case 'qwen':
            return <AlibabaModelStudioIcon size={16} />;
        case 'deepseek':
            return <DeepSeekIcon size={16} />;
        case 'mistral':
            return <MistralIcon size={16} />;
        case 'groq':
            return <GroqIcon size={16} />;
        case 'perplexity':
            return <PerplexityIcon size={16} />;
        case 'cohere':
            return <CohereIcon size={16} />;
        case 'together':
            return <TogetherIcon size={16} />;
        case 'ai21':
            return <AI21Icon size={16} />;
        case 'cerebras':
            return <CerebrasIcon size={16} />;
        case 'sambanova':
            return <SambaNovaIcon size={16} />;
        case 'fireworks':
            return <FireworksIcon size={16} />;
        case 'nvidia':
            return <NvidiaIcon size={16} />;
        case 'zai':
            return <ZaiIcon size={16} />;
        case 'hyperbolic':
            return <HyperbolicIcon size={16} />;
        case 'novita':
            return <NovitaIcon size={16} />;
        case 'yi':
            return <YiIcon size={16} />;
        case 'kilo':
            return <KiloIcon size={16} />;
        case 'neon':
            return <NeonIcon size={16} />;
        case 'custom':
            return <Server size={14} className="text-gray-400" />;
        default:
            return <Server size={14} />;
    }
};

// Local storage key: shared with the controller-facing store module
// (utils/aiSettingsStore) so panel and agent writes serialize on one queue.

// Model Edit Modal Component
interface ModelEditModalProps {
    model: AIModel | null;
    providerId: string;
    provider?: AIProvider;
    isNew: boolean;
    onSave: (model: AIModel) => void;
    onClose: () => void;
}

const ModelEditModal: React.FC<ModelEditModalProps> = ({ model, providerId, provider, isNew, onSave, onClose }) => {
    const t = useTranslation();
    const modalDrag = useDraggableModal();
    const [initialForm] = useState(() => ({
        name: model?.name || '',
        displayName: model?.displayName || '',
        maxTokens: model?.maxTokens || 4096,
        maxTokensChosen: model?.maxTokensChosen ?? false,
        maxContextTokens: model?.maxContextTokens ?? 0,
        maxContextTokensChosen: model?.maxContextTokensChosen ?? false,
        supportsStreaming: model?.supportsStreaming ?? true,
        supportsTools: model?.supportsTools ?? false,
        supportsVision: model?.supportsVision ?? false,
        supportsThinking: model?.supportsThinking ?? false,
        isEnabled: model?.isEnabled ?? true,
    }));
    const [formData, setFormData] = useState(initialForm);
    // A click outside dropped the model being added or edited; while the form
    // differs from what it opened with, only Cancel closes it (Discussion #1527).
    const guarded = useGuardedClose({
        guard: JSON.stringify(formData) !== JSON.stringify(initialForm) ? 'dirty' : null,
        onClose,
        escape: true,
    });

    const handleNameChange = (name: string) => {
        setFormData((prev) => {
            const spec = lookupModelSpec(name);
            const discovered = provider && providerModelSnapshot(provider, name);
            if (discovered) return { ...prev, name, maxContextTokens: discovered.maxContextTokens || 0, maxContextTokensChosen: false,
                supportsStreaming: discovered.supportsStreaming ?? true, supportsTools: discovered.supportsTools ?? false,
                supportsVision: discovered.supportsVision ?? false, supportsThinking: discovered.supportsThinking ?? false };
            if (!spec) return { ...prev, name };
            return {
                ...prev,
                name,
                displayName: spec.displayName,
                maxTokens: spec.maxTokens,
                maxTokensChosen: false,
                maxContextTokens: spec.maxContextTokens,
                maxContextTokensChosen: false,
                supportsStreaming: spec.supportsStreaming,
                supportsTools: spec.supportsTools,
                supportsVision: spec.supportsVision,
                supportsThinking: spec.supportsThinking,
            };
        });
    };

    const handleSave = () => {
        if (!formData.name.trim()) return;
        onSave(buildSavedModelRecord({
            previous: model,
            isNew,
            providerId,
            id: model?.id || generateId(),
            form: formData,
        }) as AIModel);
    };

    return (
        <div className="fixed inset-0 z-[60] flex items-center justify-center" role="dialog" aria-modal="true" aria-label={t('ai.settings.modelEditorAria')}>
            <div className="absolute inset-0 bg-black/60" onClick={guarded.requestBackdropClose} />
            <div {...modalDrag.panelProps} className="ai-settings-panel relative bg-gray-800 rounded-lg shadow-2xl w-full max-w-md p-6 animate-scale-in">
                <h3 {...modalDrag.dragHandleProps} className="text-lg font-semibold mb-4 flex items-center gap-2 cursor-grab active:cursor-grabbing select-none">
                    <Cpu size={20} className="text-purple-400" />
                    {isNew ? t('ai.settings.addModel') : t('ai.settings.editModel')}
                </h3>

                <div className="space-y-4">
                    {/* Model Name */}
                    <div>
                        <label className="block text-sm text-gray-400 mb-1">{t('ai.settings.modelName')}</label>
                        <input type="text" value={formData.name} onChange={(e) => handleNameChange(e.target.value)} placeholder={t('ai.settings.modelNamePlaceholder')} className="w-full px-3 py-2 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500" autoFocus />
                        {isNew && lookupModelSpec(formData.name) && <span className="text-xs text-green-400 mt-1 block">{t('ai.settings.knownModelHint')}</span>}
                        {isNew && formData.name.trim() && !lookupModelSpec(formData.name) && <span className="text-xs text-amber-400 mt-1 block">{t('ai.settings.unverifiedModelHint')}</span>}
                    </div>

                    {/* Display Name */}
                    <div>
                        <label className="block text-sm text-gray-400 mb-1">{t('ai.settings.displayName')}</label>
                        <input type="text" value={formData.displayName} onChange={(e) => setFormData({ ...formData, displayName: e.target.value })} placeholder={t('ai.settings.displayNamePlaceholder')} className="w-full px-3 py-2 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500" />
                    </div>

                    {/* Max Tokens */}
                    <div>
                        <label className="block text-sm text-gray-400 mb-1">{t('ai.settings.maxTokens')}</label>
                        <input
                            type="number"
                            value={formData.maxTokens}
                            onChange={(e) =>
                                setFormData({
                                    ...formData,
                                    maxTokens: parseInt(e.target.value) || 4096,
                                    // An emptied field goes back to the starting value, which is no choice.
                                    maxTokensChosen: parseInt(e.target.value) > 0,
                                })
                            }
                            className="w-full px-3 py-2 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500"
                        />
                    </div>

                    {/* Capabilities */}
                    <div>
                        <label className="block text-sm text-gray-400 mb-2">{t('ai.settings.capabilities')}</label>
                        <div className="flex flex-wrap gap-3">
                            <Checkbox checked={formData.supportsStreaming} onChange={(v) => setFormData({ ...formData, supportsStreaming: v })} label={<span className="text-sm">⚡ {t('ai.settings.streaming')}</span>} />
                            <Checkbox checked={formData.supportsTools} onChange={(v) => setFormData({ ...formData, supportsTools: v })} label={<span className="text-sm">🔧 {t('ai.settings.tools')}</span>} />
                            <Checkbox checked={formData.supportsVision} onChange={(v) => setFormData({ ...formData, supportsVision: v })} label={<span className="text-sm">👁 {t('ai.settings.vision')}</span>} />
                            <Checkbox checked={formData.supportsThinking} onChange={(v) => setFormData({ ...formData, supportsThinking: v })} label={<span className="text-sm">💭 {t('ai.settings.thinking')}</span>} />
                        </div>
                    </div>

                    {/* Context Window */}
                    <div>
                        <label className="block text-sm text-gray-400 mb-1">{t('ai.settings.contextWindow')}</label>
                        <input
                            type="number"
                            value={formData.maxContextTokens || ''}
                            onChange={(e) =>
                                setFormData({
                                    ...formData,
                                    maxContextTokens: parseInt(e.target.value) || 0,
                                    maxContextTokensChosen: parseInt(e.target.value) > 0,
                                })
                            }
                            placeholder={t('ai.settings.contextWindowPlaceholder')}
                            className="w-full px-3 py-2 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500"
                        />
                    </div>

                    {/* Enabled Toggle */}
                    <Checkbox checked={formData.isEnabled} onChange={(v) => setFormData({ ...formData, isEnabled: v })} label={<span className="text-sm">{t('ai.settings.enabled')}</span>} />
                </div>

                {/* Actions */}
                <div className="flex justify-end gap-3 mt-6">
                    <button onClick={onClose} className="px-4 py-2 text-sm text-gray-400 hover:text-white transition-colors">
                        {t('ai.settings.cancel')}
                    </button>
                    <button onClick={handleSave} disabled={!formData.name.trim()} className="px-4 py-2 bg-purple-600 hover:bg-purple-700 disabled:opacity-50 disabled:cursor-not-allowed rounded-lg text-sm transition-colors flex items-center gap-2">
                        <Check size={14} />
                        {isNew ? t('ai.settings.addModel') : t('ai.settings.saveChanges')}
                    </button>
                </div>
            </div>
            {guarded.confirmOpen && guarded.confirmKind && (
                <GuardedCloseConfirm
                    kind={guarded.confirmKind}
                    canAbort={guarded.canAbort}
                    onKeep={guarded.cancelConfirm}
                    onConfirm={guarded.confirmAndClose}
                />
            )}
        </div>
    );
};

export const AISettingsPanel: React.FC<AISettingsPanelProps> = ({ isOpen, onClose }) => {
    const modalDrag = useDraggableModal();
    const [settings, setSettings] = useState<AISettings>(getDefaultAISettings());
    const [settingsLoaded, setSettingsLoaded] = useState(false);
    const settingsRef = useRef(settings);
    useLayoutEffect(() => { settingsRef.current = settings; });
    // Deliberate human API-key edits not yet flushed to the keyring. Only
    // providers with a pending generation are written to `ai_apikey_*`: a plain
    // preference change (or a controller update) never re-writes a stored
    // key, and a later preference save cannot discard a pending key edit.
    const dirtyApiKeysRef = useRef(new DirtyApiKeyEdits());
    const pendingDraftRef = useRef<{ base: AISettings; edited: AISettings } | null>(null);
    const inFlightDraftsRef = useRef<{ base: AISettings; edited: AISettings }[]>([]);
    const failedDraftsRef = useRef<{ base: AISettings; edited: AISettings }[]>([]);
    const [activeTab, setActiveTab] = useState<'providers' | 'models' | 'advanced' | 'prompt' | 'plugins' | 'macros' | 'mcp'>('providers');
    const [showMarketplace, setShowMarketplace] = useState(false);
    const [showPluginBrowser, setShowPluginBrowser] = useState(false);
    const [plugins, setPlugins] = useState<PluginManifest[]>([]);
    const t = useTranslation();
    const saveTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);

    // Agent mode state (synced with localStorage)
    const [selectedAgentMode, setSelectedAgentMode] = useState<string>(() => {
        try {
            return localStorage.getItem('aeroftp_ai_agent_mode') || 'normal';
        } catch {
            return 'normal';
        }
    });

    // Load plugins
    useEffect(() => {
        invoke<PluginManifest[]>('list_plugins')
            .then(setPlugins)
            .catch(() => setPlugins([]));
    }, []);
    const [expandedProviders, setExpandedProviders] = useState<Set<string>>(new Set());
    // null means every model group is open. The first toggle freezes the set
    // so a later provider does not pop back open on its own.
    const [expandedModelProviders, setExpandedModelProviders] = useState<Set<string> | null>(null);
    const [testingProvider, setTestingProvider] = useState<string | null>(null);
    const [testResults, setTestResults] = useState<Record<string, { status: 'success' | 'error'; message?: string } | null>>({});
    const [detectingModels, setDetectingModels] = useState<string | null>(null);
    const [fetchingModels, setFetchingModels] = useState<string | null>(null);
    const [availableModels, setAvailableModels] = useState<{
        providerId: string;
        metadata: DiscoveredModelInfo[];
    } | null>(null);
    const [addedModels, setAddedModels] = useState<Set<string>>(new Set());
    const [showApiKey, setShowApiKey] = useState<Record<string, boolean>>({});
    const [modelFilter, setModelFilter] = useState('');
    const [showUnfitModels, setShowUnfitModels] = useState(false);
    const refreshedCatalogs = useRef(new Set<string>());

    // Ollama pull model state
    const [pullModelName, setPullModelName] = useState('');
    const [isPulling, setIsPulling] = useState(false);
    // Closing drops the pull progress while Ollama goes on downloading: the backdrop is inert during a pull and the
    // X or Done asks first (Discussion #1527).
    const guarded = useGuardedClose({ guard: isPulling ? 'busy' : null, onClose });
    const [pullProgress, setPullProgress] = useState<{
        status: string;
        percent: number;
    } | null>(null);
    const pullListenerCleanupRef = useRef<(() => void) | null>(null);
    const pullResetTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

    const addedProviderTypesSet = useMemo(() => new Set(settings.providers.map((p) => p.type)), [settings.providers]);

    // Model editing state
    const [editingModel, setEditingModel] = useState<{
        model: AIModel | null;
        providerId: string;
        isNew: boolean;
    } | null>(null);

    const clearPullListener = useCallback(() => {
        if (pullListenerCleanupRef.current) {
            pullListenerCleanupRef.current();
            pullListenerCleanupRef.current = null;
        }
    }, []);

    const clearPullResetTimer = useCallback(() => {
        if (pullResetTimerRef.current) {
            clearTimeout(pullResetTimerRef.current);
            pullResetTimerRef.current = null;
        }
    }, []);

    // Clear debounced save on unmount
    useEffect(() => {
        return () => {
            if (saveTimeoutRef.current) clearTimeout(saveTimeoutRef.current);
            clearPullListener();
            clearPullResetTimer();
        };
    }, [clearPullListener, clearPullResetTimer]);

    useEffect(() => {
        if (isOpen) return;
        clearPullListener();
        clearPullResetTimer();
        setIsPulling(false);
        setPullProgress(null);
    }, [clearPullListener, clearPullResetTimer, isOpen]);

    // Load settings from localStorage (sync) + vault (async) + API keys from OS Keyring
    useEffect(() => {
        let generation = 0;
        // Helper: hydrate parsed settings with API keys from OS Keyring
        const hydrateApiKeys = async (parsed: AISettings): Promise<{ settings: AISettings; migrated: boolean }> => {
            let migrated = false;
            for (const provider of parsed.providers) {
                // Convert date strings back to Date objects
                provider.createdAt = new Date(provider.createdAt);
                provider.updatedAt = new Date(provider.updatedAt);

                // Migration: if apiKey exists in localStorage copy, move it to keyring
                if (provider.apiKey) {
                    try {
                        await invoke('store_credential', {
                            account: `ai_apikey_${provider.id}`,
                            password: provider.apiKey,
                        });
                        migrated = true;
                    } catch (e) {
                        console.warn(`Failed to migrate API key for ${provider.name} to keyring:`, e);
                    }
                } else {
                    // Load from keyring
                    try {
                        const key = await invoke<string>('get_credential', {
                            account: `ai_apikey_${provider.id}`,
                        });
                        provider.apiKey = key;
                    } catch {
                        // Key not in keyring yet: leave empty
                    }
                }
            }
            return { settings: parsed, migrated };
        };

        const applySettings = (incoming: AISettings) => {
            setSettings(prev => {
                let merged = incoming;
                for (const draft of [...failedDraftsRef.current, ...inFlightDraftsRef.current, ...(pendingDraftRef.current ? [pendingDraftRef.current] : [])]) {
                    merged = mergeAiSettingsDraft(draft.base, draft.edited, merged);
                }
                return {
                    ...merged,
                    providers: merged.providers.map(p => ({
                        ...p,
                        createdAt: new Date(p.createdAt),
                        updatedAt: new Date(p.updatedAt),
                        apiKey: prev.providers.find(current => current.id === p.id)?.apiKey ?? p.apiKey,
                    })),
                };
            });
        };

        const loadVaultSettings = async () => {
            const current = ++generation;
            try {
                const vaultData = await secureGetWithFallback<AISettings>('ai_settings', AI_SETTINGS_KEY);
                if (current !== generation) return;
                if (vaultData && vaultData.providers && vaultData.providers.length > 0) {
                    vaultData.providers = reconcileProviderNames(vaultData.providers);
                    vaultData.models = reconcileProviderModels(vaultData.models, vaultData.providers);
                    const { settings: vaultHydrated } = await hydrateApiKeys(vaultData);
                    if (current !== generation) return;
                    applySettings(vaultHydrated);
                }
            } catch {
                // Vault unavailable, localStorage data already loaded above
            }
            if (current === generation) setSettingsLoaded(true);
        };

        const loadSettings = async () => {
            const current = ++generation;
            // 1. Synchronous localStorage read for immediate UI
            const saved = localStorage.getItem(AI_SETTINGS_KEY);
            if (saved) {
                try {
                    const parsed = JSON.parse(saved) as AISettings;
                    parsed.providers = reconcileProviderNames(parsed.providers);
                    parsed.models = reconcileProviderModels(parsed.models, parsed.providers);
                    const { settings: hydrated, migrated } = await hydrateApiKeys(parsed);
                    if (current !== generation) return;
                    applySettings(hydrated);

                    // After migration, strip API keys from localStorage
                    if (migrated) {
                        const stripped = {
                            ...hydrated,
                            providers: hydrated.providers.map((p: AIProvider) => ({
                                ...p,
                                apiKey: undefined,
                            })),
                        };
                        localStorage.setItem(AI_SETTINGS_KEY, JSON.stringify(stripped));
                        logger.debug('[AI Settings] Migrated API keys from localStorage to OS Keyring');
                    }
                } catch (e) {
                    console.error('Failed to parse AI settings:', e);
                }
            }

            // 2. Async vault read: overrides localStorage if vault has data
            if (current === generation) await loadVaultSettings();
        };
        void loadSettings();
        const unsubscribe = onVaultReady(() => { void loadVaultSettings(); });
        return () => { generation++; unsubscribe(); };
    }, []);

    // Report the panel's REAL mounted visibility: the GUI controller's
    // settings_open(ai) committed check trusts this, so a lazy first mount of
    // the DevTools chain cannot claim the modal open before it renders.
    useEffect(() => {
        window.dispatchEvent(new CustomEvent(AI_SETTINGS_OPEN_EVENT, { detail: { open: isOpen } }));
        return () => {
            if (isOpen) window.dispatchEvent(new CustomEvent(AI_SETTINGS_OPEN_EVENT, { detail: { open: false } }));
        };
    }, [isOpen]);

    // Merge public-blob changes written outside this panel (a bounded
    // controller update, or this panel's own flushed save). Pending human
    // API-key edits survive: the incoming blob carries no keys, so each
    // provider keeps the key this panel currently holds, and its edit generation
    // is left alone for the next flush.
    useEffect(() => {
        const onExternal = (e: Event) => {
            const detail = (e as CustomEvent).detail as AISettings | undefined;
            if (!detail || !Array.isArray(detail.providers)) return;
            setSettings(prev => {
                let publicSettings = detail;
                for (const draft of [...failedDraftsRef.current, ...inFlightDraftsRef.current, ...(pendingDraftRef.current ? [pendingDraftRef.current] : [])]) {
                    publicSettings = mergeAiSettingsDraft(draft.base, draft.edited, publicSettings);
                }
                const next = {
                ...publicSettings,
                providers: publicSettings.providers.map(p => ({
                    ...p,
                    createdAt: new Date(p.createdAt),
                    updatedAt: new Date(p.updatedAt),
                    apiKey: prev.providers.find(current => current.id === p.id)?.apiKey,
                })),
                };
                return next;
            });
        };
        window.addEventListener(AI_SETTINGS_EVENT, onExternal);
        return () => window.removeEventListener(AI_SETTINGS_EVENT, onExternal);
    }, []);

    // Save settings: API keys go to OS Keyring, rest to localStorage + vault (debounced)
    // B14: async persistence with error logging instead of fire-and-forget.
    // Only providers with a DELIBERATE human key edit since the last flush
    // (dirtyApiKeysRef) touch the keyring: hydrated keys are not re-written on
    // every debounce, so an unrelated preference save performs zero secret
    // writes and cannot clobber a key edit still being typed.
    const saveSettings = useCallback((newSettings: AISettings) => {
        pendingDraftRef.current = { base: pendingDraftRef.current?.base ?? settingsRef.current, edited: newSettings };
        settingsRef.current = newSettings;
        setSettings(newSettings);

        if (saveTimeoutRef.current) clearTimeout(saveTimeoutRef.current);
        saveTimeoutRef.current = setTimeout(async () => {
            const draft = pendingDraftRef.current;
            pendingDraftRef.current = null;
            if (!draft) return;
            inFlightDraftsRef.current.push(draft);
            // Store only deliberately edited API keys in OS Keyring
            const dirty = dirtyApiKeysRef.current;
            const keyringErrors: string[] = [];
            const keyEdits = draft.edited.providers.map(provider => ({ provider, generation: dirty.capture(provider.id) }));
            for (const { provider, generation } of keyEdits) {
                if (provider.apiKey && generation !== undefined) {
                    try {
                        await invoke('store_credential', {
                            account: `ai_apikey_${provider.id}`,
                            password: provider.apiKey,
                        });
                        dirty.complete(provider.id, generation);
                    } catch (e) {
                        // Kept dirty so the next save retries the same edit.
                        keyringErrors.push(`${provider.name}: ${e}`);
                    }
                }
            }
            if (keyringErrors.length > 0) {
                console.error('[AISettings] Failed to persist API keys:', keyringErrors);
            }

            // Persist the public blob through the shared serialized queue;
            // updateAiSettingsBlob strips apiKey fields defensively and keeps
            // the localStorage fallback until the vault write resolves.
            try {
                const retries = [...failedDraftsRef.current];
                await updateAiSettingsBlob(existing => {
                    const latest = retries.reduce((current, failed) => mergeAiSettingsDraft(failed.base, failed.edited, current), existing ?? draft.base);
                    return mergeAiSettingsDraft(draft.base, draft.edited, latest);
                });
                failedDraftsRef.current = failedDraftsRef.current.filter(failed => !retries.includes(failed));
            } catch (e) {
                // Keep this deliberate delta for the next save; a newer publication must not erase it.
                failedDraftsRef.current.push(draft);
                console.error('[AISettings] Vault persist failed, localStorage retained as fallback:', e);
            } finally {
                inFlightDraftsRef.current = inFlightDraftsRef.current.filter(current => current !== draft);
            }
        }, 300);
    }, []);

    // Add provider from preset
    const addProviderFromPreset = (preset: (typeof PROVIDER_PRESETS)[0]) => {
        const now = new Date();
        const newProvider: AIProvider = {
            id: generateId(),
            ...preset,
            apiKey: '',
            createdAt: now,
            updatedAt: now,
        };

        // Add default models for this provider
        const defaultModels = DEFAULT_MODELS[preset.type] || [];
        const newModels: AIModel[] = defaultModels.map((m) => ({
            id: generateId(),
            providerId: newProvider.id,
            ...m,
        }));

        saveSettings({
            ...settings,
            providers: [...settings.providers, newProvider],
            models: [...settings.models, ...newModels],
        });

        setExpandedProviders(new Set([...expandedProviders, newProvider.id]));
    };

    // Update provider
    const updateProvider = (provider: AIProvider, commit = true) => {
        saveSettings(withProviderEdit(settingsRef.current, provider, commit));
    };

    // Delete provider
    const deleteProvider = (providerId: string) => {
        // Remove API key from OS Keyring
        invoke('delete_credential', { account: `ai_apikey_${providerId}` }).catch(() => {});
        saveSettings({
            ...settings,
            providers: settings.providers.filter((p) => p.id !== providerId),
            models: settings.models.filter((m) => m.providerId !== providerId),
        });
    };

    // Toggle provider enabled
    const toggleProviderEnabled = (providerId: string) => {
        saveSettings({
            ...settings,
            providers: settings.providers.map((p) => (p.id === providerId ? { ...p, isEnabled: !p.isEnabled, updatedAt: new Date() } : p)),
        });
    };

    // Test provider connection (calls real backend API validation)
    const testProvider = async (provider: AIProvider) => {
        // B21: Use functional updater to avoid stale closure
        setTestingProvider(() => provider.id);
        setTestResults((prev) => ({ ...prev, [provider.id]: null }));

        try {
            if (!provider.apiKey && provider.type !== 'ollama') {
                throw new Error('API key required');
            }

            const model = provider.type === 'bedrock'
                ? settings.models.find((m) => m.providerId === provider.id && m.isEnabled)?.name
                : undefined;
            if (provider.type === 'bedrock' && !model) {
                throw new Error(t('ai.settings.bedrockNeedsModel'));
            }

            const result = await invoke<boolean>('ai_test_provider', {
                providerType: provider.type,
                baseUrl: provider.baseUrl,
                apiKey: provider.apiKey || null,
                model: model || null,
            });

            if (result) {
                setTestResults((prev) => ({
                    ...prev,
                    [provider.id]: { status: 'success' },
                }));
            } else {
                throw new Error('Connection test returned false');
            }
        } catch (error: any) {
            const msg = typeof error === 'string' ? error : error?.message || t('ai.settings.testFailed');
            setTestResults((prev) => ({
                ...prev,
                [provider.id]: { status: 'error', message: msg },
            }));
        } finally {
            setTestingProvider(() => null);
        }
    };

    // Detect Ollama models via Tauri IPC (ai_list_models)
    const detectOllamaModels = async (provider: AIProvider) => {
        setDetectingModels(provider.id);
        try {
            const metadata = normalizeModelCatalog(await invoke('ai_list_models', {
                providerType: 'ollama',
                baseUrl: provider.baseUrl,
                apiKey: null,
                includeMetadata: true,
            }));

            // The list is about the server that was asked, not about one the user has typed since.
            const current = settingsRef.current;
            const live = current.providers.find(p => p.id === provider.id && p.type === provider.type && p.baseUrl === provider.baseUrl);
            if (!live) return;
            if (metadata.length === 0) {
                setTestResults((prev) => ({
                    ...prev,
                    [provider.id]: { status: 'error', message: t('ai.settings.fetchModelsEmpty') },
                }));
                return;
            }

            const existingNames = current.models.filter((m) => m.providerId === provider.id).map((m) => m.name);
            // Models saved before the server said what they can do learn it here,
            // unless the user has edited them.
            const known = current.models.map(model => model.providerId === provider.id
                ? refreshUntouchedModel(model, live, metadata.find(info => info.id === model.name)) : model);
            const added = metadata
                .filter(info => !existingNames.includes(info.id))
                .map((info, index) => resolveProviderModel(applyDiscoveredModelDefaults({
                    id: generateId(),
                    providerId: provider.id,
                    name: info.id,
                    displayName: info.id
                        .split(':')[0]
                        .replace(/-/g, ' ')
                        .replace(/\b\w/g, (c: string) => c.toUpperCase()),
                    isEnabled: true,
                    isDefault: existingNames.length === 0 && index === 0,
                }) as AIModel, live, info) as AIModel);
            const models = [...known, ...added];
            if (JSON.stringify(models) !== JSON.stringify(current.models)) saveSettings({ ...current, models });
            setTestResults((prev) => ({
                ...prev,
                [provider.id]: { status: 'success' },
            }));
        } catch {
            setTestResults((prev) => ({
                ...prev,
                [provider.id]: { status: 'error', message: t('ai.settings.ollamaNotReachable') },
            }));
        } finally {
            setDetectingModels(null);
        }
    };

    // Pull (download) a model from the Ollama registry
    const handlePullModel = async (provider: AIProvider) => {
        if (!pullModelName.trim() || isPulling) return;
        clearPullListener();
        clearPullResetTimer();
        setIsPulling(true);
        setPullProgress({ status: 'Starting...', percent: 0 });

        const streamId = `pull_${Date.now()}`;

        pullListenerCleanupRef.current = createTauriListener<{
            status: string;
            total?: number;
            completed?: number;
            done: boolean;
        }>(`ollama-pull-${streamId}`, (event) => {
            const { status, total, completed, done } = event.payload;
            if (done) {
                setPullProgress({ status: 'Complete!', percent: 100 });
                clearPullListener();
                clearPullResetTimer();
                pullResetTimerRef.current = setTimeout(() => {
                    setIsPulling(false);
                    setPullProgress(null);
                    setPullModelName('');
                    // Refresh model list, of the provider as it is after the download
                    const live = settingsRef.current.providers.find(p => p.id === provider.id && p.type === provider.type);
                    if (live) detectOllamaModels(live);
                }, 1500);
                return;
            }
            const percent = total && completed ? Math.round((completed / total) * 100) : 0;
            setPullProgress({ status, percent });
        });

        try {
            await invoke('ollama_pull_model', {
                baseUrl: provider.baseUrl || 'http://localhost:11434',
                modelName: pullModelName.trim(),
                streamId,
            });
        } catch (error) {
            setPullProgress({ status: `Error: ${error}`, percent: 0 });
            clearPullListener();
            clearPullResetTimer();
            pullResetTimerRef.current = setTimeout(() => {
                setIsPulling(false);
                setPullProgress(null);
            }, 3000);
        }
    };

    // Fetch available models from provider API
    const fetchProviderModels = async (provider: AIProvider) => {
        setFetchingModels(provider.id);
        setAddedModels(new Set());
        try {
            const catalog = await invoke<DiscoveredModelInfo[]>('ai_list_models', {
                providerType: provider.type,
                baseUrl: provider.baseUrl,
                apiKey: provider.apiKey || null,
                includeMetadata: true,
            });
            const metadata = normalizeModelCatalog(catalog);
            const current = settingsRef.current;
            const live = current.providers.find(p => p.id === provider.id && p.type === provider.type && p.baseUrl === provider.baseUrl);
            if (!live) return;
            setShowUnfitModels(false);
            setAvailableModels({ providerId: provider.id, metadata });
            // What the user set by hand before the list was read stays.
            const refresh = live.type === 'ollama' || live.type === 'neon' ? refreshUntouchedModel : resolveProviderModel;
            const models = current.models.map(model => model.providerId === provider.id
                ? refresh(model, live, metadata.find(m => m.id === model.name)) as AIModel : model);
            if (JSON.stringify(models) !== JSON.stringify(current.models)) saveSettings({ ...current, models });
        } catch (error: any) {
            const msg = typeof error === 'string' ? error : error?.message || t('ai.settings.fetchModelsError');
            setTestResults((prev) => ({
                ...prev,
                [provider.id]: { status: 'error', message: msg },
            }));
            setAvailableModels(null);
        } finally {
            setFetchingModels(null);
        }
    };

    // Add a model from the available models list
    const addModelFromList = (provider: AIProvider, modelName: string) => {
        const current = settingsRef.current;
        const existingNames = current.models.filter((m) => m.providerId === provider.id).map((m) => m.name);
        if (existingNames.includes(modelName)) {
            setAddedModels((prev) => new Set(prev).add(modelName));
            return;
        }
        const noExisting = existingNames.length === 0;
        const newModel = resolveProviderModel(applyDiscoveredModelDefaults({
            id: generateId(),
            providerId: provider.id,
            name: modelName,
            displayName:
                modelName
                    .split('/')
                    .pop()
                    ?.split(':')[0]
                    ?.replace(/-/g, ' ')
                    .replace(/\b\w/g, (c) => c.toUpperCase()) || modelName,
            isEnabled: true,
            isDefault: noExisting,
        }) as AIModel, provider, availableModels?.metadata.find(m => m.id === modelName)) as AIModel;
        saveSettings({
            ...current,
            models: [...current.models, newModel],
        });
        setAddedModels((prev) => new Set(prev).add(modelName));
    };

    // Save model (create or update)
    const saveModel = (model: AIModel) => {
        const previous = settings.models.find(m => m.id === model.id);
        const provider = settings.providers.find(p => p.id === model.providerId);
        const automatic = resolveProviderModel({ ...model, capabilityOverrides: undefined }, provider);
        const overrides = { ...(previous?.name === model.name ? previous.capabilityOverrides : {}) };
        // Nobody has said yet what this model can do: only the edit itself tells a choice from a starting value.
        const unread = previous?.name === model.name && automatic.capabilitySource !== 'provider' && automatic.capabilitySource !== 'registry'
            ? previous : undefined;
        for (const key of CAPABILITY_KEYS) {
            if (model[key] !== automatic[key] || (unread && model[key] !== unread[key])) overrides[key] = model[key];
            else if (!unread) delete overrides[key];
        }
        model = resolveProviderModel({ ...model, capabilityOverrides: overrides }, provider) as AIModel;
        const existingIndex = settings.models.findIndex((m) => m.id === model.id);
        if (existingIndex >= 0) {
            // Update
            saveSettings({
                ...settings,
                models: settings.models.map((m) => (m.id === model.id ? model : m)),
            });
        } else {
            // Create
            saveSettings({
                ...settings,
                models: [...settings.models, model],
            });
        }
        setEditingModel(null);
    };

    // Get models for a provider
    const getProviderModels = (providerId: string) => settings.models.filter((m) => m.providerId === providerId);

    // Get unused presets
    const unusedPresets = PROVIDER_PRESETS.filter((preset) => preset.type === 'custom' || !settings.providers.some((p) => p.type === preset.type));

    // Refresh saved router models too, without opening the catalog or sending a
    // generation request. Results are scoped to the still-current endpoint.
    useEffect(() => {
        if (!isOpen) { refreshedCatalogs.current.clear(); return; }
        if (!settingsLoaded) return;
        for (const provider of settings.providers) {
            if (provider.type !== 'openrouter' || provider.baseUrl.replace(/\/+$/, '') !== 'https://openrouter.ai/api/v1'
                || !settings.models.some(m => m.providerId === provider.id)) continue;
            const scope = `${provider.id}:${provider.baseUrl}`;
            if (refreshedCatalogs.current.has(scope)) continue;
            refreshedCatalogs.current.add(scope);
            invoke<DiscoveredModelInfo[]>('ai_list_models', { providerType: provider.type, baseUrl: provider.baseUrl, includeMetadata: true })
                .then(catalog => {
                    const metadata = normalizeModelCatalog(catalog);
                    const current = settingsRef.current;
                    const live = current.providers.find(p => p.id === provider.id && p.type === provider.type && p.baseUrl === provider.baseUrl);
                    if (!live || !Array.isArray(catalog)) return;
                    const models = current.models.map(m => m.providerId === provider.id
                        ? resolveProviderModel(m, live, metadata.find(info => info.id === m.name)) as AIModel : m);
                    if (JSON.stringify(models) !== JSON.stringify(current.models)) saveSettings({ ...current, models });
                }).catch(() => { /* Keep cached/unknown capabilities while offline. */ });
        }
    }, [isOpen, settingsLoaded, settings.providers, settings.models]);

    const modelGroupOpen = (id: string) => expandedModelProviders === null || expandedModelProviders.has(id);
    const toggleModelGroup = (id: string) => {
        setExpandedModelProviders(prev => {
            const base = prev ?? new Set(settings.providers.map(provider => provider.id));
            const next = new Set(base);
            if (next.has(id)) next.delete(id);
            else next.add(id);
            return next;
        });
    };

    if (!isOpen) return null;

    return (
        <div className="fixed inset-0 z-50 flex items-start justify-center pt-4" role="dialog" aria-modal="true"
            data-gui-owned="settings" data-gui-area="ai" data-gui-safe={['providers', 'models', 'advanced'].includes(activeTab)}>
            <div className="absolute inset-0 bg-black/50 backdrop-blur-sm" onClick={guarded.requestBackdropClose} />

            <div {...modalDrag.panelProps} className="ai-settings-panel relative bg-gray-900 text-gray-100 rounded-lg shadow-2xl w-full max-w-5xl max-h-[95vh] overflow-hidden flex flex-col animate-scale-in">
                {/* Header (drag handle: move the modal like the other draggable modals) */}
                <div {...modalDrag.dragHandleProps} className="flex shrink-0 items-center justify-between px-6 py-4 border-b border-gray-700 cursor-grab active:cursor-grabbing select-none">
                    <div className="flex items-center gap-3">
                        <Cpu className="text-purple-400" size={24} />
                        <h2 className="text-xl font-semibold">{t('ai.settings.title')}</h2>
                    </div>
                    <button onClick={guarded.requestClose} className="p-2 hover:bg-gray-700 rounded-lg transition-colors">
                        <X size={20} />
                    </button>
                </div>

                {/* Tabs. Chip style, same language as the IntroHub tab strip.
                    The old underline sat inside the bar's own border and the
                    selected fill used a gray utility the theme sheet remaps,
                    so the active tab read as a broken slab. */}
                <div className="ai-settings-tabs" role="tablist">
                    {[
                        {
                            id: 'providers',
                            label: t('ai.settings.providers'),
                            icon: <Server size={14} />,
                        },
                        {
                            id: 'models',
                            label: t('ai.settings.models'),
                            icon: <Cpu size={14} />,
                        },
                        {
                            id: 'advanced',
                            label: t('ai.settings.advanced'),
                            icon: <Sliders size={14} />,
                        },
                        {
                            id: 'prompt',
                            label: t('ai.settings.prompt'),
                            icon: <MessageSquare size={14} />,
                        },
                        {
                            id: 'plugins',
                            label: t('ai.settings.plugins'),
                            icon: <Puzzle size={14} />,
                        },
                        {
                            id: 'mcp',
                            label: 'MCP',
                            icon: <Server size={14} />,
                        },
                        {
                            id: 'macros',
                            label: t('ai.settings.macros'),
                            icon: <Layers size={14} />,
                        },
                    ].map((tab) => (
                        <button key={tab.id} id={`ai-settings-tab-${tab.id}`} type="button" role="tab" aria-selected={activeTab === tab.id} aria-controls="ai-settings-tabpanel" onClick={() => setActiveTab(tab.id as typeof activeTab)} className="ai-settings-tab">
                            {tab.icon}
                            {tab.label}
                        </button>
                    ))}
                </div>

                {/* Content */}
                <div id="ai-settings-tabpanel" role="tabpanel" aria-labelledby={`ai-settings-tab-${activeTab}`} className="min-h-0 flex-1 overflow-y-auto p-6">
                    {activeTab === 'providers' && (
                        <div className="space-y-4">
                            {/* Add Provider: Marketplace Button */}
                            {unusedPresets.length > 0 && (
                                <div className="flex items-center gap-3 mb-4">
                                    <button onClick={() => setShowMarketplace(true)} className="flex items-center gap-2 px-4 py-2 bg-purple-600 hover:bg-purple-700 rounded-lg text-sm font-medium text-white transition-colors">
                                        <Plus size={14} />
                                        {t('ai.marketplace.browseProviders')}
                                    </button>
                                    <span className="text-xs text-gray-500">
                                        {t('ai.marketplace.availableCount', { count: unusedPresets.length })}
                                    </span>
                                </div>
                            )}

                            {/* Provider List */}
                            {settings.providers.length === 0 ? (
                                <div className="text-center py-12 text-gray-500">
                                    <Server size={48} className="mx-auto mb-4 opacity-50" />
                                    <p>{t('ai.settings.noProvidersConfigured')}</p>
                                    <p className="text-sm mt-2">{t('ai.settings.addProviderHint')}</p>
                                </div>
                            ) : (
                                <div className="space-y-3">
                                    {settings.providers.map((provider) => (
                                        <div key={provider.id} className="bg-gray-800 rounded-lg border border-gray-700 overflow-hidden">
                                            {/* Provider Header */}
                                            <div className="flex items-center gap-3 px-4 py-3">
                                                <button
                                                    onClick={() => {
                                                        const newExpanded = new Set(expandedProviders);
                                                        if (newExpanded.has(provider.id)) {
                                                            newExpanded.delete(provider.id);
                                                        } else {
                                                            newExpanded.add(provider.id);
                                                        }
                                                        setExpandedProviders(newExpanded);
                                                    }}
                                                    className="p-1 hover:bg-gray-700 rounded"
                                                >
                                                    {expandedProviders.has(provider.id) ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
                                                </button>

                                                <div className="text-lg">{getProviderIcon(provider.type)}</div>

                                                <div className="flex-1">
                                                    <div className="font-medium">{provider.name}</div>
                                                    <div className="text-xs text-gray-500">{provider.baseUrl}</div>
                                                </div>

                                                {/* Status indicator */}
                                                <div className={`w-2 h-2 rounded-full ${provider.isEnabled && (provider.apiKey || provider.type === 'ollama') ? 'bg-green-500' : provider.isEnabled ? 'bg-yellow-500' : 'bg-gray-500'}`} title={provider.isEnabled && (provider.apiKey || provider.type === 'ollama') ? t('ai.settings.active') : provider.isEnabled ? t('ai.settings.missingApiKey') : t('ai.settings.disabled')} />

                                                {/* Toggle */}
                                                <button onClick={() => toggleProviderEnabled(provider.id)} className={`px-3 py-1 text-xs rounded-full transition-colors ${provider.isEnabled ? 'bg-green-500/20 text-green-400' : 'bg-gray-700 text-gray-400'}`}>
                                                    {provider.isEnabled ? t('ai.settings.enabled') : t('ai.settings.disabled')}
                                                </button>

                                                {/* Delete */}
                                                <button onClick={() => deleteProvider(provider.id)} className="p-2 text-gray-400 hover:text-red-400 hover:bg-red-500/10 rounded-lg transition-colors" title={t('ai.settings.deleteProvider')}>
                                                    <Trash2 size={16} />
                                                </button>
                                            </div>

                                            {/* Expanded content */}
                                            {expandedProviders.has(provider.id) && (
                                                <div className="px-4 pb-4 border-t border-gray-700 pt-4 space-y-3">
                                                    {/* API Key */}
                                                    <div>
                                                        <label className="block text-sm text-gray-400 mb-1">
                                                            <Key size={12} className="inline mr-1" />
                                                            {t('ai.settings.apiKey')}
                                                        </label>
                                                        <div className="flex gap-2">
                                                            <div className="flex-1 relative">
                                                                <input
                                                                    type={showApiKey[provider.id] ? 'text' : 'password'}
                                                                    value={provider.type === 'ollama' ? 'ollama' : provider.apiKey || ''}
                                                                    onChange={(e) => {
                                                                        if (provider.type !== 'ollama') {
                                                                            dirtyApiKeysRef.current.mark(provider.id);
                                                                            updateProvider({
                                                                                ...provider,
                                                                                apiKey: e.target.value,
                                                                            });
                                                                        }
                                                                    }}
                                                                    disabled={provider.type === 'ollama'}
                                                                    placeholder={provider.type === 'ollama' ? 'ollama' : t('ai.settings.enterApiKey')}
                                                                    className={`w-full px-3 py-2 pr-9 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500 ${provider.type === 'ollama' ? 'opacity-60 cursor-not-allowed' : ''}`}
                                                                />
                                                                <button data-agent="deny" tabIndex={-1}
                                                                    type="button"
                                                                    onClick={() =>
                                                                        setShowApiKey((prev) => ({
                                                                            ...prev,
                                                                            [provider.id]: !prev[provider.id],
                                                                        }))
                                                                    }
                                                                    className="absolute right-2 top-1/2 -translate-y-1/2 text-gray-500 hover:text-gray-300 transition-colors"
                                                                    title={showApiKey[provider.id] ? t('ai.settings.hideKey') : t('ai.settings.showKey')}
                                                                >
                                                                    {showApiKey[provider.id] ? <EyeOff size={14} /> : <Eye size={14} />}
                                                                </button>
                                                            </div>
                                                            <button onClick={() => testProvider(provider)} disabled={testingProvider === provider.id} className="px-4 py-2 bg-purple-600 hover:bg-purple-700 disabled:opacity-50 rounded-lg text-sm flex items-center gap-2 transition-colors">
                                                                {testingProvider === provider.id ? <span className="animate-spin">⏳</span> : <Zap size={14} />}
                                                                {t('ai.settings.test')}
                                                            </button>
                                                            {!(provider.type === 'bedrock' && provider.baseUrl.includes('bedrock-runtime.')) && <button onClick={() => fetchProviderModels(provider)} disabled={fetchingModels === provider.id || (!provider.apiKey && provider.type !== 'ollama')} className="px-4 py-2 bg-indigo-600 hover:bg-indigo-700 disabled:opacity-50 rounded-lg text-sm flex items-center gap-2 transition-colors whitespace-nowrap" title={t('ai.settings.browseModels')}>
                                                                {fetchingModels === provider.id ? <span className="animate-spin">⏳</span> : <List size={14} />}
                                                                {t('ai.settings.fetchModels')}
                                                            </button>}
                                                            {provider.type === 'ollama' && (
                                                                <button onClick={() => detectOllamaModels(provider)} disabled={detectingModels === provider.id} className="px-4 py-2 bg-cyan-600 hover:bg-cyan-700 disabled:opacity-50 rounded-lg text-sm flex items-center gap-2 transition-colors whitespace-nowrap" title={t('ai.settings.detectOllamaModelsTooltip')}>
                                                                    {detectingModels === provider.id ? <span className="animate-spin">⏳</span> : <span>🔍</span>}
                                                                    {t('ai.settings.detectModels')}
                                                                </button>
                                                            )}
                                                        </div>
                                                        {testResults[provider.id] && (
                                                            <div className={`mt-2 text-xs flex items-center gap-1 ${testResults[provider.id]?.status === 'success' ? 'text-green-400' : 'text-red-400'}`}>
                                                                {testResults[provider.id]?.status === 'success' ? (
                                                                    <>
                                                                        <Check size={12} /> {t('ai.settings.testSuccess')}
                                                                    </>
                                                                ) : (
                                                                    <>
                                                                        <AlertCircle size={12} /> {t('ai.settings.testFailed')}
                                                                        {testResults[provider.id]?.message ? `: ${testResults[provider.id]!.message}` : ''}
                                                                    </>
                                                                )}
                                                            </div>
                                                        )}
                                                        {provider.type === 'ollama' && testResults[provider.id]?.status === 'success' && (
                                                            <div className="mt-1 text-xs text-cyan-400">
                                                                {t('ai.settings.modelsAvailable', {
                                                                    count: getProviderModels(provider.id).length,
                                                                })}
                                                            </div>
                                                        )}

                                                        {/* Pull model section (Ollama only) */}
                                                        {provider.type === 'ollama' && (
                                                            <div className="mt-3 border-t border-gray-700/50 pt-3">
                                                                <div className="text-[10px] text-gray-500 mb-1.5">{t('ai.settings.downloadModel')}</div>
                                                                <div className="flex items-center gap-2">
                                                                    <input
                                                                        type="text"
                                                                        value={pullModelName}
                                                                        onChange={(e) => setPullModelName(e.target.value)}
                                                                        placeholder={t('ai.settings.pullModelPlaceholder')}
                                                                        className="flex-1 px-2 py-1 bg-gray-700 border border-gray-600 rounded text-xs text-white placeholder-gray-500 focus:outline-none focus:border-cyan-500"
                                                                        disabled={isPulling}
                                                                        onKeyDown={(e) => {
                                                                            if (e.key === 'Enter') handlePullModel(provider);
                                                                        }}
                                                                    />
                                                                    <button onClick={() => handlePullModel(provider)} disabled={isPulling || !pullModelName.trim()} className="px-3 py-1 bg-cyan-600 hover:bg-cyan-500 disabled:bg-gray-700 disabled:text-gray-500 text-white rounded text-xs font-medium transition-colors flex items-center gap-1">
                                                                        {isPulling ? '...' : t('ai.settings.pullModel')}
                                                                    </button>
                                                                </div>
                                                                {pullProgress && (
                                                                    <div className="mt-2">
                                                                        <TransferProgressBar percentage={pullProgress.percent} filename={pullProgress.status} size="sm" variant="gradient" />
                                                                    </div>
                                                                )}
                                                            </div>
                                                        )}

                                                        {/* GPU Monitor */}
                                                        {provider.type === 'ollama' && (
                                                            <div className="mt-3">
                                                                <OllamaGpuMonitor baseUrl={provider.baseUrl || 'http://localhost:11434'} visible={true} />
                                                            </div>
                                                        )}

                                                        {/* Context Caching Info */}
                                                        {provider.type === 'google' && (
                                                            <div className="mt-3 p-2 rounded bg-gray-800/30 border border-gray-700/50">
                                                                <div className="flex items-center gap-2 text-xs text-gray-400 mb-1">
                                                                    <span className="text-cyan-400">{'\u26A1'}</span>
                                                                    <span className="font-medium text-gray-300">{t('ai.settings.contextCaching')}</span>
                                                                </div>
                                                                <p className="text-[11px] text-gray-500">{t('ai.settings.contextCachingDesc')}</p>
                                                            </div>
                                                        )}
                                                    </div>

                                                    {provider.type === 'custom' && (
                                                        <div>
                                                            <label htmlFor={`provider-name-${provider.id}`} className="block text-sm text-gray-400 mb-1">{t('ai.settings.displayName')}</label>
                                                            <input
                                                                id={`provider-name-${provider.id}`}
                                                                type="text"
                                                                value={provider.name}
                                                                maxLength={120}
                                                                onChange={(e) => updateProvider({ ...provider, name: e.target.value })}
                                                                onBlur={(e) => updateProvider({ ...provider, name: e.target.value.trim() || PROVIDER_PRESETS.find(p => p.type === 'custom')!.name })}
                                                                className="w-full px-3 py-2 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500"
                                                            />
                                                        </div>
                                                    )}

                                                    {/* Base URL */}
                                                    <div>
                                                        <label className="block text-sm text-gray-400 mb-1">
                                                            <Globe size={12} className="inline mr-1" />
                                                            {t('ai.settings.baseUrl')}
                                                        </label>
                                                        <input
                                                            type="text"
                                                            value={provider.baseUrl}
                                                            onChange={(e) =>
                                                                updateProvider({
                                                                    ...provider,
                                                                    baseUrl: e.target.value,
                                                                }, false)
                                                            }
                                                            onBlur={(e) =>
                                                                updateProvider({
                                                                    ...provider,
                                                                    baseUrl: e.target.value,
                                                                })
                                                            }
                                                            placeholder={provider.type === 'neon' ? 'https://br-...-api.ai.c-....aws.neon.tech' : t('ai.settings.baseUrlPlaceholder')}
                                                            className="w-full px-3 py-2 bg-gray-900 border border-gray-600 rounded-lg text-sm font-mono focus:outline-none focus:ring-2 focus:ring-purple-500"
                                                        />
                                                    </div>

                                                    {/* Models for this provider */}
                                                    {provider.type === 'bedrock' && (
                                                        <p className="text-xs text-amber-300">{t('ai.settings.bedrockSetup')}</p>
                                                    )}
                                                    <div>
                                                        <label className="block text-sm text-gray-400 mb-2">
                                                            <Cpu size={12} className="inline mr-1" />
                                                            {t('ai.settings.modelsCount', {
                                                                count: getProviderModels(provider.id).length,
                                                            })}
                                                        </label>
                                                        <div className="flex flex-wrap gap-2">
                                                            {getProviderModels(provider.id).map((model) => (
                                                                <div key={model.id} className={`px-3 py-1.5 rounded-lg text-xs flex items-center gap-2 ${model.isEnabled ? 'bg-gray-700 text-white' : 'bg-gray-800 text-gray-500'}`}>
                                                                    {model.displayName}
                                                                    {model.supportsTools && <span title={t('ai.settings.supportsTools')}>🔧</span>}
                                                                    {model.supportsVision && <span title={t('ai.settings.supportsVision')}>👁</span>}
                                                                    {model.supportsThinking && <span title={t('ai.settings.thinking')}>💭</span>}
                                                                </div>
                                                            ))}
                                                        </div>
                                                    </div>
                                                </div>
                                            )}
                                        </div>
                                    ))}
                                </div>
                            )}
                        </div>
                    )}

                    {activeTab === 'models' && (
                        <div className="space-y-4">
                            {settings.providers.length === 0 ? (
                                <div className="text-center py-12 text-gray-500">
                                    <Cpu size={48} className="mx-auto mb-4 opacity-50" />
                                    <p>{t('ai.settings.noProvidersForModels')}</p>
                                    <p className="text-sm mt-2">{t('ai.settings.addProviderFirst')}</p>
                                </div>
                            ) : (
                                <>
                                    {settings.providers.map((provider) => {
                                        const providerModels = getProviderModels(provider.id);
                                        return (
                                            <div key={provider.id} className="bg-gray-800 rounded-lg border border-gray-700 overflow-hidden">
                                                <button
                                                    type="button"
                                                    data-model-group={provider.id}
                                                    aria-expanded={modelGroupOpen(provider.id)}
                                                    onClick={() => toggleModelGroup(provider.id)}
                                                    className="ai-model-group-header"
                                                >
                                                    {modelGroupOpen(provider.id) ? <ChevronDown size={16} className="shrink-0 text-gray-400" /> : <ChevronRight size={16} className="shrink-0 text-gray-400" />}
                                                    {getProviderIcon(provider.type)}
                                                    <span className="font-medium">{provider.name}</span>
                                                    <span className="text-xs text-gray-500">
                                                        (
                                                        {t('ai.settings.modelsCountLabel', {
                                                            count: providerModels.length,
                                                        })}
                                                        )
                                                    </span>
                                                </button>

                                                {modelGroupOpen(provider.id) && <div className="p-3 space-y-2 border-t border-gray-700">
                                                    {providerModels.map((model) => (
                                                        <div key={model.id} className="flex items-center gap-3 p-2 bg-gray-900/50 rounded-lg">
                                                            {/* Enable/Disable Toggle */}
                                                            <button
                                                                onClick={() => {
                                                                    saveSettings({
                                                                        ...settings,
                                                                        models: settings.models.map((m) => (m.id === model.id ? { ...m, isEnabled: !m.isEnabled } : m)),
                                                                    });
                                                                }}
                                                                className={`w-4 h-4 rounded border-2 flex items-center justify-center transition-colors ${model.isEnabled ? 'bg-purple-600 border-purple-600' : 'border-gray-500 hover:border-gray-400'}`}
                                                            >
                                                                {model.isEnabled && <Check size={10} />}
                                                            </button>

                                                            {/* Model Info */}
                                                            <div className="flex-1">
                                                                <div className="font-mono text-sm text-gray-100">{model.name}</div>
                                                                <div className="text-xs text-gray-400 flex items-center gap-1.5">
                                                                    <span>{model.displayName}</span>
                                                                    {lookupModelSpec(model.name)?.lifecycleStatus === 'retired' && (
                                                                        <span className="inline-flex items-center gap-1 text-red-400" title={t('ai.settings.retiredModelHint')}>
                                                                            <AlertCircle size={11} />
                                                                            {t('ai.settings.retiredModel')}
                                                                        </span>
                                                                    )}
                                                                    {getModelCapabilitySource(model) === 'unknown' && (
                                                                        <span className="inline-flex items-center gap-1 text-amber-400" title={t('ai.settings.unverifiedModelHint')}>
                                                                            <AlertCircle size={11} />
                                                                            {t('ai.settings.unverifiedCapabilities')}
                                                                        </span>
                                                                    )}
                                                                </div>
                                                            </div>

                                                            {/* Capabilities */}
                                                            <div className="flex gap-1.5 text-xs flex-wrap">
                                                                {model.supportsTools && (
                                                                    <span className="px-1.5 py-0.5 bg-blue-500/20 text-blue-400 rounded" title={t('ai.settings.functionCalling')}>
                                                                        🔧
                                                                    </span>
                                                                )}
                                                                {model.supportsVision && (
                                                                    <span className="px-1.5 py-0.5 bg-green-500/20 text-green-400 rounded" title={t('ai.settings.vision')}>
                                                                        👁
                                                                    </span>
                                                                )}
                                                                {model.supportsStreaming && (
                                                                    <span className="px-1.5 py-0.5 bg-purple-500/20 text-purple-400 rounded" title={t('ai.settings.streaming')}>
                                                                        ⚡
                                                                    </span>
                                                                )}
                                                                {model.supportsThinking && (
                                                                    <span className="px-1.5 py-0.5 bg-amber-500/20 text-amber-400 rounded" title={t('ai.settings.thinkingReasoning')}>
                                                                        💭
                                                                    </span>
                                                                )}
                                                                {model.toolCallQuality && (
                                                                    <span className="px-1.5 py-0.5 bg-yellow-500/10 text-yellow-400 rounded font-mono" title={t('ai.settings.toolQuality', { quality: model.toolCallQuality })}>
                                                                        {'★'.repeat(model.toolCallQuality)}
                                                                        {'☆'.repeat(5 - model.toolCallQuality)}
                                                                    </span>
                                                                )}
                                                                {model.bestFor &&
                                                                    model.bestFor.length > 0 &&
                                                                    model.bestFor.map((tag) => (
                                                                        <span key={tag} className="px-1.5 py-0.5 bg-cyan-500/10 text-cyan-400 rounded">
                                                                            {tag}
                                                                        </span>
                                                                    ))}
                                                                {provider.type === 'ollama' &&
                                                                    (() => {
                                                                        const family = detectOllamaModelFamily(model.name);
                                                                        if (!family) return null;
                                                                        return (
                                                                            <span className="text-[9px] px-1.5 py-0.5 bg-cyan-900/30 text-cyan-400 rounded border border-cyan-800/50" title={FAMILY_HINT_KEYS[family.family] ? t(FAMILY_HINT_KEYS[family.family]) : undefined}>
                                                                                {family.family}
                                                                            </span>
                                                                        );
                                                                    })()}
                                                            </div>

                                                            {/* Default Toggle */}
                                                            <button
                                                                onClick={() => {
                                                                    saveSettings({
                                                                        ...settings,
                                                                        models: settings.models.map((m) => ({
                                                                            ...m,
                                                                            isDefault: m.providerId === model.providerId ? m.id === model.id : m.isDefault,
                                                                        })),
                                                                    });
                                                                }}
                                                                className={`px-2 py-1 text-xs rounded transition-colors ${model.isDefault ? 'bg-yellow-500/20 text-yellow-400' : 'bg-gray-700 text-gray-500 hover:text-white'}`}
                                                                title={t('ai.settings.setDefault')}
                                                            >
                                                                {model.isDefault ? '★ ' + t('ai.settings.defaultBadge') : t('ai.settings.setDefault')}
                                                            </button>

                                                            {/* Edit */}
                                                            <button
                                                                onClick={() =>
                                                                    setEditingModel({
                                                                        model: model,
                                                                        providerId: provider.id,
                                                                        isNew: false,
                                                                    })
                                                                }
                                                                className="p-1.5 text-gray-500 hover:text-blue-400 hover:bg-blue-500/10 rounded transition-colors"
                                                                title={t('ai.settings.editModelTooltip')}
                                                            >
                                                                <Edit2 size={14} />
                                                            </button>

                                                            {/* Delete */}
                                                            <button
                                                                onClick={() => {
                                                                    saveSettings({
                                                                        ...settings,
                                                                        models: settings.models.filter((m) => m.id !== model.id),
                                                                    });
                                                                }}
                                                                className="p-1.5 text-gray-500 hover:text-red-400 hover:bg-red-500/10 rounded transition-colors"
                                                                title={t('ai.settings.removeModel')}
                                                            >
                                                                <Trash2 size={14} />
                                                            </button>
                                                        </div>
                                                    ))}

                                                    {/* Add Custom Model */}
                                                    <button
                                                        onClick={() =>
                                                            setEditingModel({
                                                                model: null,
                                                                providerId: provider.id,
                                                                isNew: true,
                                                            })
                                                        }
                                                        className="w-full py-2 text-sm text-gray-400 hover:text-white hover:bg-gray-700/50 rounded-lg flex items-center justify-center gap-2 transition-colors"
                                                    >
                                                        <Plus size={14} />
                                                        {t('ai.settings.addCustomModel')}
                                                    </button>
                                                </div>}
                                            </div>
                                        );
                                    })}
                                </>
                            )}

                            {/* Auto-Routing section (inside Models tab) */}
                            <div className="mt-6 pt-4 border-t border-gray-700/50">
                                <div className="flex items-center justify-between p-4 bg-gray-800 rounded-lg">
                                    <div>
                                        <h3 className="font-medium flex items-center gap-2">
                                            <Zap size={14} className="text-purple-400" /> {t('ai.settings.autoRouting')}
                                        </h3>
                                        <p className="text-sm text-gray-400">{t('ai.settings.autoRoutingDescription')}</p>
                                    </div>
                                    <button
                                        onClick={() =>
                                            saveSettings({
                                                ...settings,
                                                autoRouting: {
                                                    ...settings.autoRouting,
                                                    enabled: !settings.autoRouting.enabled,
                                                },
                                            })
                                        }
                                        className={`px-4 py-2 rounded-lg text-sm transition-colors ${settings.autoRouting.enabled ? 'bg-purple-600 text-white' : 'bg-gray-700 text-gray-400'}`}
                                    >
                                        {settings.autoRouting.enabled ? t('ai.settings.enabled') : t('ai.settings.disabled')}
                                    </button>
                                </div>

                                {settings.autoRouting.enabled && (
                                    <div className="space-y-3 mt-3">
                                        <p className="text-sm text-gray-400 mb-4">{t('ai.settings.autoRoutingInstruction')}</p>

                                        {[
                                            {
                                                type: 'code_generation' as const,
                                                label: t('ai.settings.codeGeneration'),
                                                desc: t('ai.settings.codeGenerationDesc'),
                                            },
                                            {
                                                type: 'code_review' as const,
                                                label: t('ai.settings.codeReview'),
                                                desc: t('ai.settings.codeReviewDesc'),
                                            },
                                            {
                                                type: 'quick_answer' as const,
                                                label: t('ai.settings.quickAnswer'),
                                                desc: t('ai.settings.quickAnswerDesc'),
                                            },
                                            {
                                                type: 'file_analysis' as const,
                                                label: t('ai.settings.fileAnalysis'),
                                                desc: t('ai.settings.fileAnalysisDesc'),
                                            },
                                            {
                                                type: 'terminal_command' as const,
                                                label: t('ai.settings.terminalCommands'),
                                                desc: t('ai.settings.terminalCommandsDesc'),
                                            },
                                            {
                                                type: 'general' as const,
                                                label: t('ai.settings.general'),
                                                desc: t('ai.settings.generalDesc'),
                                            },
                                        ].map((task) => {
                                            const rule = settings.autoRouting.rules.find((r) => r.taskType === task.type);
                                            const allModels = settings.providers.filter((p) => p.isEnabled && (p.apiKey || p.type === 'ollama')).flatMap((p) => settings.models.filter((m) => m.providerId === p.id && m.isEnabled).map((m) => ({ ...m, providerName: p.name })));

                                            return (
                                                <div key={task.type} className="flex items-center gap-4 p-3 bg-gray-800 rounded-lg">
                                                    <div className="flex-1">
                                                        <div className="font-medium text-sm">{task.label}</div>
                                                        <div className="text-xs text-gray-500">{task.desc}</div>
                                                    </div>
                                                    <div className="flex flex-col gap-1">
                                                        <span className="text-[10px] uppercase tracking-wide text-gray-500">{t('ai.settings.routingPreferred')}</span>
                                                        <select
                                                            value={rule?.preferredModelId || ''}
                                                            onChange={(e) => {
                                                                const newRules = settings.autoRouting.rules.filter((r) => r.taskType !== task.type);
                                                                if (e.target.value) {
                                                                    // Carry the existing fallback across a change of preferred model,
                                                                    // unless it would now point at the same model and turn the
                                                                    // failover into a pointless retry of the endpoint that failed.
                                                                    const keptFallback = rule?.fallbackModelId && rule.fallbackModelId !== e.target.value
                                                                        ? { fallbackModelId: rule.fallbackModelId }
                                                                        : {};
                                                                    newRules.push({
                                                                        taskType: task.type,
                                                                        preferredModelId: e.target.value,
                                                                        ...keptFallback,
                                                                    });
                                                                }
                                                                saveSettings({
                                                                    ...settings,
                                                                    autoRouting: {
                                                                        ...settings.autoRouting,
                                                                        rules: newRules,
                                                                    },
                                                                });
                                                            }}
                                                            className="px-3 py-1.5 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500 min-w-[200px]"
                                                        >
                                                            <option value="">{t('ai.settings.autoDefault')}</option>
                                                            {allModels.map((model) => (
                                                                <option key={model.id} value={model.id}>
                                                                    {model.displayName} ({model.providerName})
                                                                </option>
                                                            ))}
                                                        </select>
                                                    </div>
                                                    <div className="flex flex-col gap-1">
                                                        <span className="text-[10px] uppercase tracking-wide text-gray-500">{t('ai.settings.routingFallback')}</span>
                                                        <select
                                                            value={rule?.fallbackModelId || ''}
                                                            disabled={!rule}
                                                            title={rule ? undefined : t('ai.settings.autoDefault')}
                                                            onChange={(e) => {
                                                                if (!rule) return;
                                                                const newRules = settings.autoRouting.rules.map((r) => {
                                                                    if (r.taskType !== task.type) return r;
                                                                    const { fallbackModelId: _dropped, ...rest } = r;
                                                                    return e.target.value ? { ...rest, fallbackModelId: e.target.value } : rest;
                                                                });
                                                                saveSettings({
                                                                    ...settings,
                                                                    autoRouting: {
                                                                        ...settings.autoRouting,
                                                                        rules: newRules,
                                                                    },
                                                                });
                                                            }}
                                                            className={`px-3 py-1.5 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-purple-500 min-w-[200px] ${!rule ? 'opacity-50 cursor-not-allowed' : ''}`}
                                                        >
                                                            <option value="">{t('ai.settings.routingNoFallback')}</option>
                                                            {allModels.filter((model) => model.id !== rule?.preferredModelId).map((model) => (
                                                                <option key={model.id} value={model.id}>
                                                                    {model.displayName} ({model.providerName})
                                                                </option>
                                                            ))}
                                                        </select>
                                                    </div>
                                                </div>
                                            );
                                        })}

                                        <div className="mt-3 p-3 bg-blue-900/20 border border-blue-600/30 rounded-lg text-xs text-blue-300">{t('ai.settings.autoRoutingTip')}</div>
                                    </div>
                                )}
                            </div>
                        </div>
                    )}

                    {/* Advanced Settings Tab */}
                    {activeTab === 'advanced' && (
                        <div className="space-y-6">
                            <div className="text-sm text-gray-400 mb-4">{t('ai.settings.advancedDescription')}</div>

                            {/* Agent Mode */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-1">{t('ai.agentMode.title')}</h4>
                                <p className="text-xs text-gray-500 mb-3">{t('ai.agentMode.description')}</p>
                                <div className="grid grid-cols-2 gap-2">
                                    {((document.documentElement.classList.contains('cyber') || document.documentElement.classList.contains('truedark')) ? (['safe', 'normal', 'expert', 'extreme'] as const) : (['safe', 'normal', 'expert'] as const)).map((mode) => {
                                        const isSelected = selectedAgentMode === mode;
                                        const icons: Record<string, React.ReactNode> = {
                                            safe: <ShieldCheck size={18} />,
                                            normal: <Shield size={18} />,
                                            expert: <Zap size={18} />,
                                            extreme: <Zap size={18} />,
                                        };
                                        const colors: Record<string, { icon: string; border: string; bg: string; ring: string }> = {
                                            safe: {
                                                icon: 'text-teal-400',
                                                border: 'border-teal-400',
                                                bg: 'bg-teal-600/10',
                                                ring: 'ring-teal-500/30',
                                            },
                                            normal: {
                                                icon: 'text-purple-400',
                                                border: 'border-purple-400',
                                                bg: 'bg-purple-600/10',
                                                ring: 'ring-purple-500/30',
                                            },
                                            expert: {
                                                icon: 'text-amber-400',
                                                border: 'border-amber-400',
                                                bg: 'bg-amber-600/10',
                                                ring: 'ring-amber-500/30',
                                            },
                                            extreme: {
                                                icon: 'text-red-400',
                                                border: 'border-red-400',
                                                bg: 'bg-red-600/10',
                                                ring: 'ring-red-500/30',
                                            },
                                        };
                                        const labels: Record<string, { name: string; desc: string }> = {
                                            safe: {
                                                name: t('ai.agentMode.safe'),
                                                desc: t('ai.agentMode.safeDesc'),
                                            },
                                            normal: {
                                                name: t('ai.agentMode.normal'),
                                                desc: t('ai.agentMode.normalDesc'),
                                            },
                                            expert: {
                                                name: t('ai.agentMode.expert'),
                                                desc: t('ai.agentMode.expertDesc'),
                                            },
                                            extreme: {
                                                name: t('ai.agentMode.extreme'),
                                                desc: t('ai.agentMode.extremeDesc'),
                                            },
                                        };
                                        const info = labels[mode];
                                        const col = colors[mode];
                                        return (
                                            <button
                                                key={mode}
                                                onClick={() => {
                                                    setSelectedAgentMode(mode);
                                                    localStorage.setItem('aeroftp_ai_agent_mode', mode);
                                                    localStorage.removeItem('aeroftp_ai_approval_profile');
                                                    localStorage.removeItem('aeroftp_ai_extreme_mode');
                                                    window.dispatchEvent(
                                                        new CustomEvent('agent-mode-changed', {
                                                            detail: mode,
                                                        })
                                                    );
                                                }}
                                                className={`agent-mode-card p-3 rounded-lg border text-left transition-all ${isSelected ? `${col.border} ${col.bg} ring-1 ${col.ring}` : 'border-gray-700 hover:border-gray-600'}`}
                                                data-mode={mode}
                                            >
                                                <div className={`${col.icon} mb-1`}>{icons[mode]}</div>
                                                <div className="font-medium text-sm text-white">{info.name}</div>
                                                <div className="text-xs text-gray-500 mt-1">{info.desc}</div>
                                            </button>
                                        );
                                    })}
                                </div>
                            </div>

                            {/* Conversation Style */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-3">{t('ai.settings.conversationStyle')}</h4>
                                <div className="flex gap-2">
                                    {(['precise', 'balanced', 'creative'] as const).map((style) => (
                                        <button
                                            key={style}
                                            onClick={() => {
                                                const newSettings = {
                                                    ...settings,
                                                    advancedSettings: {
                                                        ...settings.advancedSettings,
                                                        conversationStyle: style,
                                                        temperature: style === 'precise' ? 0.3 : style === 'creative' ? 1.2 : 0.7,
                                                    },
                                                };
                                                setSettings(newSettings);
                                                saveSettings(newSettings);
                                            }}
                                            className={`flex-1 px-4 py-2 rounded-lg text-sm font-medium transition-colors ${settings.advancedSettings?.conversationStyle === style ? 'bg-purple-600 text-white' : 'bg-gray-700 text-gray-300 hover:bg-gray-600'}`}
                                        >
                                            {style === 'precise' && '🎯 ' + t('ai.settings.precise')}
                                            {style === 'balanced' && '⚖️ ' + t('ai.settings.balanced')}
                                            {style === 'creative' && '🎨 ' + t('ai.settings.creative')}
                                        </button>
                                    ))}
                                </div>
                                <p className="text-xs text-gray-500 mt-2">{t('ai.settings.styleHelp')}</p>
                            </div>

                            {/* Temperature */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <div className="flex items-center justify-between mb-2">
                                    <h4 className="text-sm font-medium text-white">{t('ai.settings.temperature')}</h4>
                                    <span className="text-sm text-purple-400 font-mono">{(settings.advancedSettings?.temperature ?? 0.7).toFixed(1)}</span>
                                </div>
                                <input
                                    type="range"
                                    min="0"
                                    max="2"
                                    step="0.1"
                                    value={settings.advancedSettings?.temperature ?? 0.7}
                                    onChange={(e) => {
                                        const newSettings = {
                                            ...settings,
                                            advancedSettings: {
                                                ...settings.advancedSettings,
                                                temperature: parseFloat(e.target.value),
                                            },
                                        };
                                        setSettings(newSettings);
                                        saveSettings(newSettings);
                                    }}
                                    className="w-full h-2 bg-gray-700 rounded-lg appearance-none cursor-pointer accent-purple-500"
                                />
                                <div className="flex justify-between text-xs text-gray-500 mt-1">
                                    <span>{t('ai.settings.tempLow')}</span>
                                    <span>{t('ai.settings.tempHigh')}</span>
                                </div>
                            </div>

                            {/* Max Tokens */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-2">{t('ai.settings.maxResponseLength')}</h4>
                                <div className="flex items-center gap-4">
                                    <input
                                        type="number"
                                        min="256"
                                        max="32768"
                                        step="256"
                                        value={settings.advancedSettings?.maxTokens ?? 4096}
                                        onChange={(e) => {
                                            const newSettings = {
                                                ...settings,
                                                advancedSettings: {
                                                    ...settings.advancedSettings,
                                                    maxTokens: parseInt(e.target.value) || 4096,
                                                    maxTokensChosen: parseInt(e.target.value) > 0,
                                                },
                                            };
                                            setSettings(newSettings);
                                            saveSettings(newSettings);
                                        }}
                                        className="flex-1 px-3 py-2 bg-gray-700 border border-gray-600 rounded-lg text-sm text-white focus:outline-none focus:border-purple-500"
                                    />
                                    <span className="text-xs text-gray-500">{t('ai.settings.tokens')}</span>
                                </div>
                                <p className="text-xs text-gray-500 mt-2">{t('ai.settings.maxResponseHelp')}</p>
                                <p className="text-xs text-gray-500 mt-1">{t('ai.settings.maxResponseOrder')}</p>
                            </div>

                            {/* Thinking Budget */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-1">{t('ai.settings.thinkingBudget')}</h4>
                                <p className="text-[10px] text-gray-500 mb-3">{t('ai.settings.thinkingBudgetDesc')}</p>
                                <div className="flex items-center gap-2 flex-wrap mb-3">
                                    {[
                                        { label: t('ai.settings.thinkingOff'), value: 0 },
                                        { label: t('ai.settings.thinkingLight'), value: 5000 },
                                        { label: t('ai.settings.balanced'), value: 10000 },
                                        { label: t('ai.settings.thinkingDeep'), value: 25000 },
                                        { label: t('ai.settings.thinkingMaximum'), value: 100000 },
                                    ].map((preset) => (
                                        <button
                                            key={preset.value}
                                            onClick={() => {
                                                const newSettings = {
                                                    ...settings,
                                                    advancedSettings: {
                                                        ...settings.advancedSettings,
                                                        thinkingBudget: preset.value,
                                                    },
                                                };
                                                setSettings(newSettings);
                                                saveSettings(newSettings);
                                            }}
                                            className={`px-2 py-1 rounded text-[10px] font-medium transition-colors ${settings.advancedSettings?.thinkingBudget === preset.value ? 'bg-purple-600/40 text-purple-300 border border-purple-500/50' : 'bg-gray-700 text-gray-400 hover:text-gray-200 border border-gray-600'}`}
                                        >
                                            {preset.label} ({preset.value === 0 ? '0' : `${preset.value / 1000}K`})
                                        </button>
                                    ))}
                                </div>
                                <input
                                    type="range"
                                    min={0}
                                    max={100000}
                                    step={1000}
                                    value={settings.advancedSettings?.thinkingBudget || 0}
                                    onChange={(e) => {
                                        const newSettings = {
                                            ...settings,
                                            advancedSettings: {
                                                ...settings.advancedSettings,
                                                thinkingBudget: parseInt(e.target.value),
                                            },
                                        };
                                        setSettings(newSettings);
                                        saveSettings(newSettings);
                                    }}
                                    className="w-full accent-purple-500"
                                />
                                <div className="flex items-center justify-between text-[10px] text-gray-500 mt-1">
                                    <span>0 ({t('ai.settings.thinkingOff')})</span>
                                    <span className="text-purple-400 font-mono">{t('ai.settings.kTokens', { count: ((settings.advancedSettings?.thinkingBudget || 0) / 1000).toFixed(0) })}</span>
                                    <span>100K</span>
                                </div>
                            </div>

                            {/* OpenAI Responses transport */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-1">{t('ai.settings.openAIResponses')}</h4>
                                <p className="text-[10px] text-gray-500 mb-3">{t('ai.settings.openAIResponsesDesc')}</p>
                                <Checkbox
                                    checked={settings.advancedSettings?.openAIResponsesEnabled ?? true}
                                    onChange={(value) => {
                                        const newSettings = {
                                            ...settings,
                                            advancedSettings: {
                                                ...settings.advancedSettings,
                                                openAIResponsesEnabled: value,
                                            },
                                        };
                                        setSettings(newSettings);
                                        saveSettings(newSettings);
                                    }}
                                    label={<span className="text-sm text-gray-300">{t('ai.settings.openAIResponsesEnable')}</span>}
                                />
                            </div>

                            {/* Web Search (Kimi / Qwen only) */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-1">{t('ai.webSearch.title')}</h4>
                                <p className="text-[10px] text-gray-500 mb-3">{t('ai.webSearch.description')}</p>
                                <Checkbox
                                    checked={settings.advancedSettings?.webSearchEnabled || false}
                                    onChange={(v) => {
                                        const newSettings = {
                                            ...settings,
                                            advancedSettings: {
                                                ...settings.advancedSettings,
                                                webSearchEnabled: v,
                                            },
                                        };
                                        setSettings(newSettings);
                                        saveSettings(newSettings);
                                    }}
                                    label={<span className="text-sm text-gray-300">{t('ai.webSearch.enable')}</span>}
                                />
                                <p className="text-[10px] text-gray-500 mt-2 italic">{t('ai.webSearch.providerNote')}</p>
                            </div>

                            {/* Streaming Timeout */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-1">{t('ai.streamingTimeout.title')}</h4>
                                <p className="text-[10px] text-gray-500 mb-3">{t('ai.streamingTimeout.description')}</p>
                                <div className="flex items-center gap-3">
                                    <input
                                        type="number"
                                        min={30}
                                        max={600}
                                        step={10}
                                        value={settings.advancedSettings?.streamingTimeoutSecs ?? 120}
                                        onChange={(e) => {
                                            const val = Math.max(30, Math.min(600, parseInt(e.target.value) || 120));
                                            const newSettings = {
                                                ...settings,
                                                advancedSettings: {
                                                    ...settings.advancedSettings,
                                                    streamingTimeoutSecs: val,
                                                },
                                            };
                                            setSettings(newSettings);
                                            saveSettings(newSettings);
                                        }}
                                        className="w-24 px-3 py-1.5 bg-gray-900 border border-gray-600 rounded text-sm text-white focus:border-purple-500 focus:outline-none"
                                    />
                                    <span className="text-sm text-gray-400">{t('ai.streamingTimeout.seconds')}</span>
                                </div>
                                <p className="text-[10px] text-gray-500 mt-2 italic">{t('ai.streamingTimeout.hint')}</p>
                                <p className="text-[10px] text-gray-500 mt-1 italic">{t('ai.streamingTimeout.ollama')}</p>
                            </div>

                            {/* Chat History Retention */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-1">{t('ai.history.retention')}</h4>
                                <p className="text-[10px] text-gray-500 mb-3">{t('ai.history.retentionDesc')}</p>
                                <div className="flex items-center gap-3">
                                    <select
                                        value={settings.advancedSettings?.chatHistoryRetentionDays ?? 0}
                                        onChange={(e) => {
                                            const newSettings = {
                                                ...settings,
                                                advancedSettings: {
                                                    ...settings.advancedSettings,
                                                    chatHistoryRetentionDays: parseInt(e.target.value),
                                                },
                                            };
                                            setSettings(newSettings);
                                            saveSettings(newSettings);
                                        }}
                                        className="px-3 py-1.5 bg-gray-900 border border-gray-600 rounded text-sm text-white focus:border-purple-500 focus:outline-none"
                                    >
                                        <option value={0}>{t('ai.history.unlimited')}</option>
                                        <option value={30}>30 {t('ai.history.days')}</option>
                                        <option value={60}>60 {t('ai.history.days')}</option>
                                        <option value={90}>90 {t('ai.history.days')}</option>
                                        <option value={180}>180 {t('ai.history.days')}</option>
                                        <option value={365}>365 {t('ai.history.days')}</option>
                                    </select>
                                </div>
                                <p className="text-[10px] text-gray-500 mt-2 italic">{t('ai.history.retentionHint')}</p>
                            </div>
                        </div>
                    )}

                    {activeTab === 'mcp' && <McpServersPanel />}

                    {activeTab === 'plugins' && (
                        <div className="space-y-4">
                            <div className="flex items-center justify-between mb-4">
                                <div className="text-sm text-gray-400">{t('ai.settings.pluginsDesc')}</div>
                                <button onClick={() => setShowPluginBrowser(true)} className="flex items-center gap-1.5 px-3 py-1.5 bg-cyan-600 hover:bg-cyan-500 text-white text-sm rounded-lg transition-colors whitespace-nowrap">
                                    <Globe size={14} />
                                    {t('ai.plugins.browsePlugins')}
                                </button>
                            </div>

                            {plugins.length === 0 ? (
                                <div className="text-center py-12 text-gray-500">
                                    <Puzzle size={48} className="mx-auto mb-4 opacity-30" />
                                    <p className="text-lg font-medium">{t('ai.settings.noPlugins')}</p>
                                    <p className="text-sm mt-2">{t('ai.settings.pluginCreateHint')}</p>
                                </div>
                            ) : (
                                <div className="space-y-3">
                                    {plugins.map((plugin) => (
                                        <div key={plugin.id} className="bg-gray-800 rounded-lg p-4">
                                            <div className="flex items-center justify-between">
                                                <div className="flex items-center gap-3">
                                                    <Puzzle size={18} className="text-cyan-400" />
                                                    <div>
                                                        <h3 className="font-medium text-white">{plugin.name}</h3>
                                                        <p className="text-xs text-gray-400">
                                                            {'v' + plugin.version}{' '}
                                                            {t('ai.settings.pluginBy', {
                                                                author: plugin.author,
                                                            })}{' '}
                                                            -{' '}
                                                            {t('ai.settings.pluginTools', {
                                                                count: plugin.tools.length,
                                                            })}
                                                        </p>
                                                    </div>
                                                </div>
                                                <div className="flex items-center gap-2">
                                                    <span className={`text-xs px-2 py-1 rounded ${plugin.enabled !== false ? 'bg-green-900/50 text-green-400' : 'bg-gray-700 text-gray-500'}`}>{plugin.enabled !== false ? t('ai.settings.pluginEnabled') : t('ai.settings.pluginDisabled')}</span>
                                                    <button
                                                        onClick={async () => {
                                                            try {
                                                                await invoke('remove_plugin', {
                                                                    pluginId: plugin.id,
                                                                });
                                                                setPlugins((prev) => prev.filter((p) => p.id !== plugin.id));
                                                            } catch (e) {
                                                                logger.error('Failed to remove plugin', e);
                                                            }
                                                        }}
                                                        className="p-1.5 text-gray-500 hover:text-red-400 hover:bg-red-900/20 rounded transition-colors"
                                                        title={t('ai.settings.removePlugin')}
                                                    >
                                                        <Trash2 size={14} />
                                                    </button>
                                                </div>
                                            </div>
                                            {plugin.tools.length > 0 && (
                                                <div className="mt-3 flex flex-wrap gap-1.5">
                                                    {plugin.tools.map((tool) => (
                                                        <span key={tool.name} className="inline-flex items-center gap-1 bg-gray-700/60 text-gray-300 text-xs px-2 py-0.5 rounded">
                                                            <span className="text-cyan-400">&#129513;</span>
                                                            {tool.name}
                                                            <span className={`ml-1 w-1.5 h-1.5 rounded-full ${tool.dangerLevel === 'safe' ? 'bg-green-400' : tool.dangerLevel === 'high' ? 'bg-red-400' : 'bg-yellow-400'}`} />
                                                        </span>
                                                    ))}
                                                </div>
                                            )}
                                        </div>
                                    ))}
                                </div>
                            )}
                        </div>
                    )}

                    {activeTab === 'prompt' && (
                        <div className="space-y-6">
                            <div className="text-sm text-gray-400 mb-4">{t('ai.settings.promptDesc')}</div>

                            {/* CC-10: Response style / output persona */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <h4 className="text-sm font-medium text-white mb-3">{t('ai.settings.responseStyle')}</h4>
                                <div className="flex flex-wrap gap-2">
                                    {(['default', 'concise', 'explanatory', 'learning'] as const).map((style) => (
                                        <button
                                            key={style}
                                            onClick={() => {
                                                const newSettings = {
                                                    ...settings,
                                                    advancedSettings: {
                                                        ...settings.advancedSettings,
                                                        responseStyle: style,
                                                    },
                                                };
                                                setSettings(newSettings);
                                                saveSettings(newSettings);
                                            }}
                                            className={`flex-1 min-w-[120px] px-4 py-2 rounded-lg text-sm font-medium transition-colors ${(settings.advancedSettings?.responseStyle ?? 'default') === style ? 'bg-purple-600 text-white' : 'bg-gray-700 text-gray-300 hover:bg-gray-600'}`}
                                        >
                                            {style === 'default' && t('ai.settings.styleDefault')}
                                            {style === 'concise' && t('ai.settings.styleConcise')}
                                            {style === 'explanatory' && t('ai.settings.styleExplanatory')}
                                            {style === 'learning' && t('ai.settings.styleLearning')}
                                        </button>
                                    ))}
                                </div>
                            </div>

                            {/* Toggle */}
                            <div className="flex items-center justify-between p-4 bg-gray-800 rounded-lg">
                                <div>
                                    <h3 className="font-medium">{t('ai.settings.customSystemPrompt')}</h3>
                                    <p className="text-sm text-gray-400">{t('ai.settings.overrideSystemPrompt')}</p>
                                </div>
                                <button
                                    onClick={() => {
                                        const newSettings = {
                                            ...settings,
                                            advancedSettings: {
                                                ...settings.advancedSettings,
                                                useCustomPrompt: !settings.advancedSettings?.useCustomPrompt,
                                            },
                                        };
                                        saveSettings(newSettings);
                                    }}
                                    className={`px-4 py-2 rounded-lg text-sm transition-colors ${settings.advancedSettings?.useCustomPrompt ? 'bg-purple-600 text-white' : 'bg-gray-700 text-gray-400'}`}
                                >
                                    {settings.advancedSettings?.useCustomPrompt ? t('ai.settings.enabled') : t('ai.settings.disabled')}
                                </button>
                            </div>

                            {/* Editor */}
                            <div className="bg-gray-800/50 rounded-lg p-4">
                                <div className="flex items-center justify-between mb-3">
                                    <h4 className="text-sm font-medium text-white">{t('ai.settings.promptContent')}</h4>
                                    <div className="flex items-center gap-3">
                                        <span className="text-xs text-gray-500">{t('ai.settings.estimatedTokens', { count: Math.round((settings.advancedSettings?.customSystemPrompt || '').length / 4) })}</span>
                                        <button
                                            onClick={() => {
                                                const newSettings = {
                                                    ...settings,
                                                    advancedSettings: {
                                                        ...settings.advancedSettings,
                                                        customSystemPrompt: '',
                                                    },
                                                };
                                                saveSettings(newSettings);
                                            }}
                                            className="px-3 py-1 text-xs bg-gray-700 hover:bg-gray-600 rounded-lg transition-colors"
                                        >
                                            {t('ai.settings.resetToDefault')}
                                        </button>
                                    </div>
                                </div>
                                <textarea
                                    value={settings.advancedSettings?.customSystemPrompt || ''}
                                    onChange={(e) => {
                                        const newSettings = {
                                            ...settings,
                                            advancedSettings: {
                                                ...settings.advancedSettings,
                                                customSystemPrompt: e.target.value,
                                            },
                                        };
                                        saveSettings(newSettings);
                                    }}
                                    placeholder={t('ai.settings.promptPlaceholder')}
                                    className="w-full h-64 px-4 py-3 bg-gray-900 border border-gray-600 rounded-lg text-sm text-gray-200 font-mono focus:outline-none focus:ring-2 focus:ring-purple-500 resize-y"
                                    disabled={!settings.advancedSettings?.useCustomPrompt}
                                />
                                <p className="text-xs text-gray-500 mt-2">{t('ai.settings.promptHint')}</p>
                            </div>
                        </div>
                    )}

                    {activeTab === 'macros' && (
                        <div className="space-y-4">
                            <div className="text-sm text-gray-400 mb-4">{t('ai.settings.macrosDescription')}</div>

                            {DEFAULT_MACROS.map((macro) => {
                                const text = BUILTIN_MACRO_TEXT[macro.id];
                                return (
                                <div key={macro.id} className="bg-gray-800 rounded-lg p-4">
                                    <div className="flex items-center justify-between mb-2">
                                        <div className="flex items-center gap-2">
                                            <Layers size={16} className="text-purple-400" />
                                            <h3 className="font-medium text-white">{text ? t(text.name) : macro.name}</h3>
                                            <span className="text-xs bg-gray-700 px-2 py-0.5 rounded text-gray-400 font-mono">macro_{macro.name}</span>
                                        </div>
                                    </div>
                                    {text && <p className="text-sm text-gray-400 mb-3">{t(text.description)}</p>}

                                    <div className="space-y-1.5">
                                        <span className="text-xs text-gray-500 font-medium">{t('ai.settings.macroSteps')}:</span>
                                        {macro.steps.map((step, idx) => (
                                            <div key={idx} className="flex items-center gap-2 text-xs">
                                                <span className="w-5 h-5 rounded-full bg-gray-700 flex items-center justify-center text-gray-400 shrink-0">{idx + 1}</span>
                                                <span className="text-cyan-400 font-mono">{step.toolName}</span>
                                                <span className="text-gray-500">
                                                    {Object.entries(step.args)
                                                        .map(([k, v]) => `${k}=${v}`)
                                                        .join(', ')}
                                                </span>
                                            </div>
                                        ))}
                                    </div>

                                    {macro.parameters.length > 0 && (
                                        <div className="mt-3 pt-3 border-t border-gray-700">
                                            <span className="text-xs text-gray-500 font-medium">{t('ai.settings.macroParameters')}:</span>
                                            <div className="flex flex-wrap gap-1.5 mt-1">
                                                {macro.parameters.map((param) => (
                                                    <span key={param.name} className="text-xs bg-gray-700/60 text-gray-300 px-2 py-0.5 rounded">
                                                        {param.name}
                                                        {param.required ? '*' : ''}
                                                    </span>
                                                ))}
                                            </div>
                                        </div>
                                    )}
                                </div>
                                );
                            })}

                            <div className="text-xs text-gray-600 mt-4 p-3 bg-gray-800/50 rounded-lg">{t('ai.settings.macrosCustomNote')}</div>
                        </div>
                    )}
                </div>

                {/* Footer */}
                <div className="px-6 py-4 border-t border-gray-700 flex justify-between items-center">
                    <div className="flex items-center gap-2 text-xs text-gray-500">
                        <span>{t('ai.aeroAgent')} {AEROAGENT_VERSION}</span>
                        <span aria-hidden="true">|</span>
                        <span>
                            {t('ai.settings.providersEnabled', {
                                count: settings.providers.filter((p) => p.isEnabled).length,
                            })}
                        </span>
                    </div>
                    <button onClick={guarded.requestClose} className="px-4 py-2 bg-purple-600 hover:bg-purple-700 rounded-lg text-sm transition-colors">
                        {t('ai.settings.done')}
                    </button>
                </div>
            </div>

            {/* Model Edit Modal */}
            {editingModel && <ModelEditModal model={editingModel.model} providerId={editingModel.providerId} provider={settings.providers.find(p => p.id === editingModel.providerId)} isNew={editingModel.isNew} onSave={saveModel} onClose={() => setEditingModel(null)} />}

            {/* Available Models Modal */}
            {availableModels &&
                (() => {
                    const provider = settings.providers.find((p) => p.id === availableModels.providerId);
                    const existingNames = new Set(settings.models.filter((m) => m.providerId === availableModels.providerId).map((m) => m.name));
                    const { shown: filtered, hidden: unfitCount } = pickerModels(availableModels.metadata, modelFilter, showUnfitModels);

                    return (
                        <div
                            className="fixed inset-0 bg-black/60 z-[60] flex items-center justify-center"
                            onClick={() => {
                                setAvailableModels(null);
                                setModelFilter('');
                            }}
                            role="dialog"
                            aria-modal="true"
                            aria-label={t('ai.settings.fetchModelsTitle')}
                        >
                            <div className="ai-settings-panel bg-gray-800 rounded-lg border border-gray-600 w-full max-w-lg max-h-[70vh] flex flex-col animate-scale-in" onClick={(e) => e.stopPropagation()}>
                                <div className="flex items-center justify-between px-4 py-3 border-b border-gray-700">
                                    <div className="flex items-center gap-2">
                                        <List size={16} className="text-indigo-400" />
                                        <span className="font-medium text-sm">{t('ai.settings.fetchModelsTitle')}</span>
                                        {provider && <span className="text-xs text-indigo-400">({provider.type})</span>}
                                    </div>
                                    <button
                                        onClick={() => {
                                            setAvailableModels(null);
                                            setModelFilter('');
                                        }}
                                        className="p-1 hover:bg-gray-700 rounded transition-colors"
                                    >
                                        <X size={16} />
                                    </button>
                                </div>
                                <div className="px-4 py-2 border-b border-gray-700/50">
                                    <input type="text" value={modelFilter} onChange={(e) => setModelFilter(e.target.value)} placeholder={t('ai.settings.fetchModelsFilter')} className="w-full px-3 py-1.5 bg-gray-900 border border-gray-600 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-indigo-500" autoFocus />
                                    {unfitCount > 0 && (
                                        <label className="mt-2 flex items-center gap-2 text-xs text-gray-400 cursor-pointer">
                                            <input type="checkbox" checked={showUnfitModels} onChange={(e) => setShowUnfitModels(e.target.checked)} />
                                            {t('ai.settings.fetchModelsShowUnfit', { count: unfitCount })}
                                        </label>
                                    )}
                                </div>
                                <div className="flex-1 overflow-auto px-2 py-1">
                                    {filtered.length === 0 ? (
                                        <div className="text-center py-8 text-gray-500 text-sm">{t('ai.settings.fetchModelsEmpty')}</div>
                                    ) : (
                                        filtered.map((modelName) => {
                                            const alreadyAdded = existingNames.has(modelName) || addedModels.has(modelName);
                                            return (
                                                <div key={modelName} className="flex items-center justify-between px-3 py-1.5 hover:bg-gray-700/40 rounded-lg group">
                                                    <span className="text-sm font-mono text-gray-200 truncate mr-2">{modelName}</span>
                                                    {alreadyAdded ? (
                                                        <span className="text-xs text-green-400 flex items-center gap-1 shrink-0">
                                                            <Check size={12} /> {t('ai.settings.fetchModelsAdded')}
                                                        </span>
                                                    ) : (
                                                        <button onClick={() => provider && addModelFromList(provider, modelName)} className="text-xs px-2 py-0.5 bg-indigo-600 hover:bg-indigo-500 rounded text-white transition-colors opacity-0 group-hover:opacity-100 shrink-0">
                                                            {t('ai.settings.fetchModelsAdd')}
                                                        </button>
                                                    )}
                                                </div>
                                            );
                                        })
                                    )}
                                </div>
                                <div className="px-4 py-2 border-t border-gray-700/50 text-xs text-indigo-400 font-medium">
                                    {t('ai.settings.modelsAvailable', {
                                        count: availableModels.metadata.length - (showUnfitModels ? 0 : unfitCount),
                                    })}
                                </div>
                            </div>
                        </div>
                    );
                })()}
            {/* Provider Marketplace Modal */}
            <ProviderMarketplace isOpen={showMarketplace} onClose={() => setShowMarketplace(false)} onAddProvider={addProviderFromPreset} addedProviderTypes={addedProviderTypesSet} />
            {/* Plugin Browser Modal */}
            <PluginBrowser
                isOpen={showPluginBrowser}
                onClose={() => setShowPluginBrowser(false)}
                installedPluginIds={new Set(plugins.map((p) => p.id))}
                onInstalled={async () => {
                    try {
                        const list = await invoke<PluginManifest[]>('list_plugins');
                        setPlugins(list);
                    } catch (e) {
                        logger.error('Failed to refresh plugins', e);
                    }
                }}
            />
            {guarded.confirmOpen && guarded.confirmKind && (
              <GuardedCloseConfirm kind={guarded.confirmKind} canAbort={guarded.canAbort} onKeep={guarded.cancelConfirm} onConfirm={guarded.confirmAndClose} />
            )}
        </div>
    );
};

export default AISettingsPanel;
