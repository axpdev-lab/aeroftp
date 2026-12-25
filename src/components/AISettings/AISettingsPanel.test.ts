// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AISettingsPanel } from './AISettingsPanel';
import { getDefaultAISettings, type AISettings } from '../../types/ai';
import { updateAiSettingsBlob } from '../../utils/aiSettingsStore';

const backend = vi.hoisted(() => ({ blob: '', key: 'FIXTURE-OLD', writes: [] as { account: string; password: string }[],
    delayKey: undefined as Promise<void> | undefined, failKey: false, failPublic: false, configReadErrors: 0, models: [] as unknown[] }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args?: { account?: string; password?: string }) => {
    if (command === 'get_credential' && args?.account === 'config_ai_settings' && backend.configReadErrors > 0) {
        backend.configReadErrors--;
        throw new Error('STORE_NOT_READY');
    }
    if (command === 'get_credential') return args?.account === 'config_ai_settings' ? backend.blob : backend.key;
    if (command === 'store_credential') {
        const write = { account: args!.account!, password: args!.password! }; backend.writes.push(write);
        if (write.account === 'ai_apikey_p') { await backend.delayKey; if (backend.failKey) throw new Error('artificial key write failure'); backend.key = write.password; }
        else if (write.account === 'config_ai_settings') { if (backend.failPublic) throw new Error('artificial public write failure'); backend.blob = write.password; }
        return;
    }
    if (command === 'ai_list_models') return backend.models;
    if (command === 'list_plugins' || command === 'ollama_list_running') return [];
    return undefined;
}) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('./McpServersPanel', () => ({ McpServersPanel: () => null }));
vi.mock('./ProviderMarketplace', () => ({ ProviderMarketplace: () => null }));
vi.mock('./PluginBrowser', () => ({ PluginBrowser: () => null }));

let root: Root;
let host: HTMLDivElement;
beforeEach(async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    const settings: AISettings = getDefaultAISettings();
    settings.providers = [{ id: 'p', name: 'Public Fixture', type: 'custom', baseUrl: 'http://127.0.0.1:1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    backend.blob = JSON.stringify(settings); backend.key = 'FIXTURE-OLD'; backend.writes = []; backend.delayKey = undefined; backend.failKey = false; backend.failPublic = false; backend.configReadErrors = 0; backend.models = [];
    localStorage.clear();
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
    await act(async () => root.render(h(AISettingsPanel, { isOpen: true, onClose: () => {} })));
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); });
const button = (text: string) => [...host.querySelectorAll('button')].find(b => b.textContent?.trim() === text)!;
async function until(predicate: () => boolean) {
    const deadline = Date.now() + 3000;
    while (!predicate()) {
        if (Date.now() >= deadline) throw new Error('panel test timeout');
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
    }
}
async function expand() {
    await until(() => host.textContent!.includes('Public Fixture'));
    const label = [...host.querySelectorAll('*')].find(e => e.children.length === 0 && e.textContent === 'Public Fixture')!;
    await act(async () => label.parentElement!.parentElement!.querySelector<HTMLButtonElement>('button')!.click());
    return host.querySelector<HTMLInputElement>('input[type="password"]')!;
}
async function typeKey(input: HTMLInputElement, value: string) {
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });
}

it('an unrelated human preference save never rewrites a hydrated API key', async () => {
    await expand();
    await act(async () => button('ai.settings.enabled').click());
    await until(() => backend.writes.some(w => w.account === 'config_ai_settings'));
    expect(backend.writes.map(w => w.account)).toEqual(['config_ai_settings']);
    expect(backend.blob).not.toMatch(/FIXTURE-OLD|apiKey/);
    expect(backend.key).toBe('FIXTURE-OLD');
});

it('a new human key edit during a delayed old key write survives the public save and persists once', async () => {
    const input = await expand();
    let release!: () => void;
    backend.delayKey = new Promise<void>(resolve => { release = resolve; });
    await typeKey(input, 'FIXTURE-A');
    await until(() => backend.writes.some(w => w.password === 'FIXTURE-A'));
    await typeKey(input, 'FIXTURE-B');
    await act(async () => { await updateAiSettingsBlob(existing => ({ ...existing!, advancedSettings: { ...existing!.advancedSettings, temperature: 0.2 } })); });
    expect(input.value).toBe('FIXTURE-B');
    await act(async () => { backend.delayKey = undefined; release(); });
    await until(() => backend.key === 'FIXTURE-B');
    expect(backend.writes.filter(w => w.account === 'ai_apikey_p').map(w => w.password)).toEqual(['FIXTURE-A', 'FIXTURE-B']);
    expect(backend.blob).not.toMatch(/FIXTURE-A|FIXTURE-B|FIXTURE-OLD|apiKey/);
    expect(JSON.parse(backend.blob).advancedSettings.temperature).toBe(0.2);
});

it('a pending human provider toggle and agent generation update both survive debounce', async () => {
    await expand();
    await act(async () => button('ai.settings.enabled').click());
    await act(async () => { await updateAiSettingsBlob(existing => ({ ...existing!, advancedSettings: { ...existing!.advancedSettings, temperature: 0.2 } })); });
    await until(() => backend.writes.filter(w => w.account === 'config_ai_settings').length === 2);
    expect(JSON.parse(backend.blob)).toMatchObject({ providers: [{ isEnabled: false }], advancedSettings: { temperature: 0.2 } });
    expect(backend.writes.every(w => w.account === 'config_ai_settings')).toBe(true);
});

it('a failed deliberate key write remains dirty and retries on the next human save', async () => {
    const errors = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
        const input = await expand(); backend.failKey = true;
        await typeKey(input, 'FIXTURE-RETRY');
        await until(() => backend.writes.some(w => w.account === 'config_ai_settings'));
        expect(backend.key).toBe('FIXTURE-OLD');
        backend.failKey = false;
        await act(async () => button('ai.settings.enabled').click());
        await until(() => backend.key === 'FIXTURE-RETRY');
        expect(backend.writes.filter(w => w.account === 'ai_apikey_p')).toHaveLength(2);
        expect(backend.blob).not.toMatch(/FIXTURE-RETRY|apiKey/);
    } finally { errors.mockRestore(); }
});
it('unmount cancels a pending key debounce without a late credential write', async () => {
    const input = await expand();
    await typeKey(input, 'FIXTURE-CANCELLED');
    await act(async () => root.render(null));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 350)); });
    expect(backend.writes).toEqual([]);
    expect(backend.key).toBe('FIXTURE-OLD');
});

it('model groups on the Models tab collapse the way provider cards do', async () => {
    await until(() => host.textContent!.includes('Public Fixture'));
    await act(async () => button('ai.settings.models').click());
    const header = host.querySelector<HTMLButtonElement>('[data-model-group="p"]')!;
    expect(header.getAttribute('aria-expanded')).toBe('true');
    expect(host.textContent).toContain('ai.settings.addCustomModel');
    await act(async () => header.click());
    expect(header.getAttribute('aria-expanded')).toBe('false');
    expect(host.textContent).not.toContain('ai.settings.addCustomModel');
    await act(async () => header.click());
    expect(host.textContent).toContain('ai.settings.addCustomModel');
});

it('a failed public preference delta survives an external update and retries on a later edit', async () => {
    const errors = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
        const input = await expand(); backend.failPublic = true;
        await act(async () => button('ai.settings.enabled').click());
        await until(() => backend.writes.some(w => w.account === 'config_ai_settings'));
        await until(() => errors.mock.calls.some(([message]) => String(message).includes('Vault persist failed')));
        expect(JSON.parse(backend.blob).providers[0].isEnabled).toBe(true);
        backend.failPublic = false;
        await act(async () => { await updateAiSettingsBlob(existing => ({ ...existing!, advancedSettings: { ...existing!.advancedSettings, temperature: 0.2 } })); });
        expect(button('ai.settings.disabled')).toBeDefined();
        await typeKey(input, 'FIXTURE-RETRY-PUBLIC');
        await until(() => backend.writes.filter(w => w.account === 'config_ai_settings').length === 3);
        expect(JSON.parse(backend.blob)).toMatchObject({ providers: [{ isEnabled: false }], advancedSettings: { temperature: 0.2 } });
    } finally { errors.mockRestore(); }
});

it('vault-ready rehydrates the fallback and preserves a pending human edit', async () => {
    await act(async () => root.unmount());
    const fallback = getDefaultAISettings();
    fallback.providers = [{ id: 'p', name: 'Local Fixture', type: 'custom', baseUrl: 'http://127.0.0.1:1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    const vault = getDefaultAISettings();
    vault.providers = [{ ...fallback.providers[0], name: 'Vault Fixture' }];
    localStorage.setItem('aeroftp_ai_settings', JSON.stringify(fallback));
    backend.blob = JSON.stringify(vault);
    backend.configReadErrors = 1;
    root = createRoot(host);
    await act(async () => root.render(h(AISettingsPanel, { isOpen: true, onClose: () => {} })));

    await until(() => host.textContent!.includes('Local Fixture'));
    expect(host.textContent).not.toContain('Vault Fixture');
    await act(async () => button('ai.settings.enabled').click());
    await act(async () => { window.dispatchEvent(new Event('aeroftp-vault-ready')); });

    expect(host.textContent).toContain('Vault Fixture');
    expect(host.textContent).not.toContain('Local Fixture');
    expect(button('ai.settings.disabled')).toBeDefined();
});

it('keeps a dirty model editor draft on Escape until explicitly discarded', async () => {
    await act(async () => host.querySelector<HTMLButtonElement>('#ai-settings-tab-models')!.click());
    await until(() => host.querySelector('[data-model-group]') !== null);
    const addModel = [...host.querySelectorAll('button')].find(b => b.textContent?.includes('ai.settings.addCustomModel'));
    expect(addModel).toBeTruthy();
    await act(async () => addModel!.click());
    const editor = () => host.querySelector('[role="dialog"][aria-label="ai.settings.modelEditorAria"]');
    expect(editor()).toBeTruthy();
    const nameInput = host.querySelector<HTMLInputElement>('input[placeholder="ai.settings.modelNamePlaceholder"]')!;
    await typeKey(nameInput, 'sentinel-model');
    await act(async () => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); });
    expect(host.textContent).toContain('modalGuard.dirtyTitle');
    expect(editor()).toBeTruthy();
    expect(nameInput.value).toBe('sentinel-model');
    await act(async () => button('modalGuard.keepEditing').click());
    expect(editor()).toBeTruthy();
    expect(nameInput.value).toBe('sentinel-model');
    await act(async () => button('ai.settings.cancel').click());
    expect(editor()).toBeFalsy();
});

it.each([
    ['ollama', 'ai.settings.fetchModels'], ['ollama', 'ai.settings.detectModels'], ['neon', 'ai.settings.fetchModels'],
] as const)('%s: %s teaches an untouched model and keeps the choices of an edited one', async (type, press) => {
    await act(async () => root.unmount());
    const settings = getDefaultAISettings();
    settings.providers = [{ id: 'p', name: 'Public Fixture', type, baseUrl: 'http://127.0.0.1:1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    const start = { providerId: 'p', maxTokens: 4096, supportsStreaming: true, supportsTools: false, supportsVision: false,
        supportsThinking: false, supportsParallelTools: false, isEnabled: true, isDefault: false, capabilitySource: 'unknown' as const };
    const choices = { supportsTools: true, supportsStreaming: false, maxContextTokens: 64000 };
    settings.models = [{ ...start, id: 'new', name: 'new:7b', displayName: 'New' }, { ...start, ...choices, id: 'own', name: 'own:7b', displayName: 'Own' }];
    backend.blob = JSON.stringify(settings);
    backend.models = [{ id: 'new:7b', supportsTools: true, supportsVision: true }, { id: 'own:7b', supportsTools: false, supportsVision: true }];
    root = createRoot(host);
    await act(async () => root.render(h(AISettingsPanel, { isOpen: true, onClose: () => {} })));
    await expand();
    await act(async () => [...host.querySelectorAll('button')].find(b => b.textContent!.includes(press))!.click());
    await until(() => backend.writes.some(w => w.account === 'config_ai_settings'));
    const saved = Object.fromEntries((JSON.parse(backend.blob) as AISettings).models.map(m => [m.id, m]));
    expect(saved.new).toMatchObject({ supportsTools: true, supportsVision: true });
    expect(saved.own).toMatchObject({ ...choices, supportsVision: false });
});

it('Detect leaves off the tools the user switched off, on a model saved before the server was read', async () => {
    await act(async () => root.unmount());
    const settings = getDefaultAISettings();
    settings.providers = [{ id: 'p', name: 'Public Fixture', type: 'ollama', baseUrl: 'http://127.0.0.1:1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    settings.models = [{ id: 'm', providerId: 'p', name: 'own:7b', displayName: 'Own', maxTokens: 4096, supportsStreaming: true, supportsTools: true,
        supportsVision: false, supportsThinking: false, supportsParallelTools: false, isEnabled: true, isDefault: false, capabilitySource: 'unknown' }];
    backend.blob = JSON.stringify(settings);
    backend.models = [{ id: 'own:7b', supportsTools: true, supportsVision: true }];
    root = createRoot(host);
    await act(async () => root.render(h(AISettingsPanel, { isOpen: true, onClose: () => {} })));
    await until(() => host.textContent!.includes('Public Fixture'));
    const saved = () => (JSON.parse(backend.blob) as AISettings).models[0];
    const edit = async (change?: string) => {
        await act(async () => host.querySelector<HTMLButtonElement>('button[title="ai.settings.editModelTooltip"]')!.click());
        if (change) await act(async () => [...host.querySelectorAll('span')].find(l => l.children.length === 0 && l.textContent!.includes(change) && l.closest('[role="dialog"]'))!.click());
        backend.writes = [];
        await act(async () => button('ai.settings.saveChanges').click());
        await until(() => backend.writes.some(w => w.account === 'config_ai_settings'));
    };
    await act(async () => host.querySelector<HTMLButtonElement>('#ai-settings-tab-models')!.click());
    await edit('ai.settings.tools');
    expect(saved().supportsTools).toBe(false);
    // A later edit of something else must not forget it.
    await edit();
    await act(async () => host.querySelector<HTMLButtonElement>('#ai-settings-tab-providers')!.click());
    await expand();
    await act(async () => [...host.querySelectorAll('button')].find(b => b.textContent!.includes('ai.settings.detectModels'))!.click());
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 300)); });
    expect(saved().supportsTools).toBe(false);
});

it('remembers that the user wrote a limit, even at the value the app fills in', async () => {
    await act(async () => root.unmount());
    const settings = getDefaultAISettings();
    settings.providers = [{ id: 'p', name: 'Public Fixture', type: 'openai', baseUrl: 'https://api.openai.com/v1',
        isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
    settings.models = [{ id: 'm', providerId: 'p', name: 'own-model', displayName: 'Own', maxTokens: 4096, supportsStreaming: true, supportsTools: true,
        supportsVision: false, isEnabled: true, isDefault: false, capabilitySource: 'unknown' }];
    backend.blob = JSON.stringify(settings);
    root = createRoot(host);
    await act(async () => root.render(h(AISettingsPanel, { isOpen: true, onClose: () => {} })));
    await until(() => host.textContent!.includes('Public Fixture'));
    await act(async () => host.querySelector<HTMLButtonElement>('#ai-settings-tab-models')!.click());
    const write = async (type: string, value: string) => {
        const input = host.querySelector<HTMLInputElement>(`[aria-label="ai.settings.modelEditorAria"] input${type === 'window' ? '[placeholder="ai.settings.contextWindowPlaceholder"]' : `[type="${type}"]`}`)!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
            input.dispatchEvent(new Event('input', { bubbles: true }));
        });
    };
    const edit = async (...fields: [string, string][]) => {
        await act(async () => host.querySelector<HTMLButtonElement>('button[title="ai.settings.editModelTooltip"]')!.click());
        for (const [type, value] of fields) await write(type, value);
        backend.writes = [];
        await act(async () => button('ai.settings.saveChanges').click());
        await until(() => backend.writes.some(w => w.account === 'config_ai_settings'));
        const { maxTokens, maxTokensChosen, maxContextTokens, maxContextTokensChosen } = (JSON.parse(backend.blob) as AISettings).models[0];
        window = [maxContextTokens, maxContextTokensChosen];
        return [maxTokens, maxTokensChosen];
    };
    let window: unknown[] = [];
    expect(await edit()).toEqual([4096, undefined]);
    expect(await edit(['number', '8192'], ['number', '4096'])).toEqual([4096, true]);
    // A later edit of something else must not forget it.
    expect(await edit()).toEqual([4096, true]);
    // An emptied field, and a known name that brings its own value, are no choice.
    expect(await edit(['number', ''])).toEqual([4096, undefined]);
    await edit(['window', '64000']);
    expect(window).toEqual([64000, true]);
    await edit();
    expect(window).toEqual([64000, true]);
    await edit(['window', '']);
    expect(window).toEqual([undefined, undefined]);
    expect(await edit(['number', '2048'], ['window', '64000'], ['text', 'gpt-4o'])).toEqual([16384, undefined]);
    expect(window).toEqual([128000, undefined]);
});

describe('Detect while the provider changes', () => {
    const saved = () => JSON.parse(backend.blob) as AISettings;
    const type = async (input: HTMLInputElement, value: string) => {
        await typeKey(input, value);
        await act(async () => { input.focus(); input.blur(); });
    };
    const address = () => [...host.querySelectorAll('input')].find(input => input.value.startsWith('http://127.0.0.1'))!;
    const click = async (text: string) => act(async () => [...host.querySelectorAll('button')].find(b => b.textContent!.includes(text))!.click());

    beforeEach(async () => {
        await act(async () => root.unmount());
        const settings = getDefaultAISettings();
        settings.providers = [{ id: 'p', name: 'Public Fixture', type: 'ollama', baseUrl: 'http://127.0.0.1:1',
            isEnabled: true, isDefault: true, createdAt: new Date(0), updatedAt: new Date(0) }];
        settings.models = [];
        backend.blob = JSON.stringify(settings);
        root = createRoot(host);
        await act(async () => root.render(h(AISettingsPanel, { isOpen: true, onClose: () => {} })));
        await expand();
    });

    it.each([[false, ['own:7b']], [true, []]])('a list that lands after the address was edited is dropped: edited %s', async (edited, names) => {
        let land = (_: unknown) => {};
        backend.models = new Promise(resolve => { land = resolve; }) as unknown as unknown[];
        await click('ai.settings.detectModels');
        if (edited) await type(address(), 'http://127.0.0.1:2');
        await act(async () => { land([{ id: 'own:7b', supportsTools: true }]); });
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 600)); });
        expect(saved().models.map(model => model.name)).toEqual(names);
        expect(saved().providers[0].baseUrl).toBe(`http://127.0.0.1:${edited ? 2 : 1}`);
    });

    it('after a download asks the server the provider has now', async () => {
        let progress: ((event: { payload: unknown }) => void) | undefined;
        vi.mocked(listen).mockImplementation((async (name: string, handler: typeof progress) => {
            if (name.startsWith('ollama-pull-')) progress = handler;
            return () => {};
        }) as unknown as typeof listen);
        backend.models = [{ id: 'own:7b', supportsTools: true }];
        await typeKey(host.querySelector<HTMLInputElement>('input[placeholder="ai.settings.pullModelPlaceholder"]')!, 'own:7b');
        await click('ai.settings.pull');
        await until(() => !!progress);
        await type(address(), 'http://127.0.0.1:2');
        vi.mocked(invoke).mockClear();
        await act(async () => progress!({ payload: { status: 'success', done: true } }));
        await until(() => saved().models.length > 0);
        const asked = vi.mocked(invoke).mock.calls.filter(([command]) => command === 'ai_list_models').map(([, args]) => (args as { baseUrl: string }).baseUrl);
        expect(asked).toEqual(['http://127.0.0.1:2']);
    });
});
