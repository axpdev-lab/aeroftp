// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h, StrictMode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useGuiController } from './useGuiController';
import { DEFAULT_GUI_PRESENTATION } from '../gui/presentation';
import { GuiControllerBanner } from '../components/GuiControllerBanner';
import type { GuiHandlers, GuiSource } from '../gui/controller';
import { PROFILES_CHANGED_EVENT } from '../utils/serverProfileStore';

const bridge = vi.hoisted(() => ({
    callbacks: new Map<string, (event: { payload: unknown }) => void>(),
    invoke: vi.fn<(name: string, args: Record<string, unknown>) => Promise<unknown>>(),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: bridge.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    bridge.callbacks.set(name, handler);
    return () => { if (bridge.callbacks.get(name) === handler) bridge.callbacks.delete(name); };
}) }));
vi.mock('../i18n', () => ({ useTranslation: () => (key: string, args?: { agent?: string }) => `${key}${args?.agent ? ':' + args.agent : ''}` }));

let root: Root;
let host: HTMLDivElement;
let source: GuiSource;
let handlers: GuiHandlers;
const audit = vi.fn();
function Harness() {
    const controller = useGuiController(source, handlers, audit);
    return h(GuiControllerBanner, { lease: controller.lease, preferences: DEFAULT_GUI_PRESENTATION, onSpeed: controller.setSpeed, onPause: controller.setPaused, onStop: () => { void controller.stop(); } });
}
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    source = { version: 'test', locked: false, blocked: false, view: 'files', connected: true,
        activeSessionId: 's1', sessions: [], panels: { local: { path: '/local', loading: false, selection: [], entriesCount: 0 } },
        queue: { active: 0, pending: 0, failed: 0 } };
    handlers = { showView: vi.fn(), navigate: vi.fn(async (_panel, path: string) => path), refresh: vi.fn(async () => {}),
        select: vi.fn(), disconnect: vi.fn(async () => {}), stop: vi.fn(async () => {}) };
    bridge.invoke.mockReset().mockImplementation(async name => name === 'gui_intent_claim' ? { remaining_ms: 2000, actor: { id: 'agent:test', kind: 'aeroagent', label: 'AeroAgent' } } : undefined);
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); vi.restoreAllMocks(); audit.mockClear(); });
const mount = async () => { await act(async () => root.render(h(StrictMode, {}, h(Harness)))); };
async function until(predicate: () => boolean) {
    const deadline = Date.now() + 3000;
    while (!predicate()) {
        if (Date.now() >= deadline) throw new Error('hook test timeout');
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 25)); });
    }
}

async function runCommittedRefresh() {
    let result: unknown;
    await act(async () => {
        void window.__aeroftpController!.run({ name: 'refresh', args: { panel: 'local' }, pace: 'fast' }).then(reply => { result = reply; });
    });
    await until(() => result !== undefined);
    return result;
}

it('claims backend requests before executing and replies only with the structured result', async () => {
    await mount();
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'backend-id', expires_at: Date.now() + 2000, request: { name: 'refresh', args: { panel: 'local' } },
    } }));
    await until(() => bridge.invoke.mock.calls.some(([name]) => name === 'gui_intent_result'));
    expect(bridge.invoke.mock.calls[0]).toEqual(['gui_intent_claim', { id: 'backend-id' }]);
    expect(handlers.refresh).toHaveBeenCalledExactlyOnceWith('local');
    const reply = bridge.invoke.mock.calls.find(([name]) => name === 'gui_intent_result')![1];
    expect(reply.id).toBe('backend-id'); expect(reply.payload).toMatchObject({ ok: true, error: null, snapshot: { schema_version: 1 } });
    expect(host.querySelector('[data-gui-controller-badge]')).not.toBeNull();
});

it('carries the connection of the turn from the backend request to the handler', async () => {
    await mount();
    source.connected = true;
    await act(async () => root.render(h(StrictMode, {}, h(Harness))));
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'turn-id', expires_at: Date.now() + 2000, request: { name: 'disconnect' }, gui_target: 7,
    } }));
    await until(() => vi.mocked(handlers.disconnect).mock.calls.length > 0);
    expect(handlers.disconnect).toHaveBeenCalledExactlyOnceWith(7);
    // The answer goes out after the dwell: it must not reach the next test.
    await until(() => bridge.invoke.mock.calls.some(([command]) => command === 'gui_intent_result'));
});

it('never acts when a request expired, its claim was refused, or a modal is open', async () => {
    await mount();
    const event = (id: string, expires_at: number) => ({ payload: { id, expires_at, request: { name: 'disconnect' } } });
    bridge.callbacks.get('gui-intent')!(event('expired', Date.now() - 1));
    expect(bridge.invoke).not.toHaveBeenCalled();
    bridge.invoke.mockRejectedValueOnce(new Error('gui_scope_changed'));
    await act(async () => bridge.callbacks.get('gui-intent')!(event('refused', Date.now() + 2000)));
    expect(handlers.disconnect).not.toHaveBeenCalled();
    const modal = document.createElement('div'); modal.setAttribute('aria-modal', 'true'); document.body.append(modal);
    let result;
    await act(async () => { result = await window.__aeroftpController!.run({ name: 'disconnect', pace: 'fast' }); });
    expect(result).toMatchObject({ ok: false, error: 'blocked' }); modal.remove();
});

it('a human Settings modal is blocked even when marked safe; a controller-owned one admits only its safe tabs', async () => {
    source.settings = { open: null, general: { fontSize: 14 }, ai: null };
    const modal = document.createElement('div');
    modal.setAttribute('aria-modal', 'true'); modal.setAttribute('data-gui-owned', 'settings');
    modal.setAttribute('data-gui-area', 'general'); modal.setAttribute('data-gui-safe', 'true');
    const open = vi.fn(async () => { document.body.append(modal); });
    handlers.settingsOpen = open;
    handlers.settingsRead = vi.fn(async () => {});
    await mount();
    document.body.append(modal);
    let blocked;
    await act(async () => { blocked = await window.__aeroftpController!.run({ name: 'settings_read', args: { area: 'general' }, pace: 'fast' }); });
    expect(blocked).toMatchObject({ ok: false, error: 'blocked' });
    expect(handlers.settingsRead).not.toHaveBeenCalled();
    modal.remove();
    let opened: unknown;
    await act(async () => {
        void window.__aeroftpController!.run({ name: 'settings_open', args: { area: 'general' }, pace: 'fast', timeout_ms: 1000 })
            .then(reply => { opened = reply; });
    });
    await until(() => open.mock.calls.length > 0);
    source.settings.open = 'general';
    await act(async () => root.render(h(StrictMode, {}, h(Harness))));
    await until(() => opened !== undefined);
    expect(opened).toMatchObject({ ok: true });
    expect(window.__aeroftpController!.state().blocked).toBe(false);
    modal.setAttribute('data-gui-safe', 'false');
    expect(window.__aeroftpController!.state().blocked).toBe(true);
    modal.setAttribute('data-gui-safe', 'true');
    const child = document.createElement('div'); child.setAttribute('aria-modal', 'true'); modal.append(child);
    expect(window.__aeroftpController!.state().blocked).toBe(true);
    modal.remove();
});

it('refuses settings_close before dispatch for a locally opened unowned AI modal', async () => {
    source.settings = { open: 'ai', general: null, ai: null };
    handlers.settingsClose = vi.fn(async () => {});
    await mount();
    const modal = document.createElement('div');
    modal.setAttribute('aria-modal', 'true'); modal.setAttribute('data-gui-owned', 'settings');
    modal.setAttribute('data-gui-area', 'ai'); modal.setAttribute('data-gui-safe', 'true');
    document.body.append(modal);
    try {
        let reply;
        await act(async () => { reply = await window.__aeroftpController!.run({ name: 'settings_close', pace: 'fast', timeout_ms: 1000 }); });
        expect(reply).toMatchObject({ ok: false, error: 'blocked' });
        expect(handlers.settingsClose).not.toHaveBeenCalled();
    } finally { modal.remove(); }
});

it('cancels the active watch pause on broker cancellation and account changes', async () => {
    await mount();
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'cancelled', expires_at: Date.now() + 2000, request: { name: 'disconnect' },
    } }));
    await act(async () => bridge.callbacks.get('gui-intent-cancel')!({ payload: { id: 'cancelled' } }));
    await until(() => bridge.invoke.mock.calls.some(([name]) => name === 'gui_intent_result'));
    expect(handlers.disconnect).not.toHaveBeenCalled();
    let pending!: ReturnType<NonNullable<typeof window.__aeroftpController>['run']>;
    await act(async () => { pending = window.__aeroftpController!.run({ name: 'disconnect' }); });
    await act(async () => window.dispatchEvent(new Event(PROFILES_CHANGED_EVENT)));
    expect((await pending).error).toBe('lease_interrupted');
});

it('preserves Stop through the trusted pointer capture and reaches the original Stop handler', async () => {
    const listen = vi.spyOn(window, 'addEventListener'); await mount();
    await runCommittedRefresh();
    const stop = host.querySelector('[data-gui-controller-stop]')!;
    const capture = listen.mock.calls.filter(([name]) => name === 'pointerdown').slice(-1)[0][1] as EventListener;
    await act(async () => capture({ isTrusted: true, target: stop } as unknown as Event));
    expect(host.querySelector('[data-gui-controller-badge]')).not.toBeNull();
    await act(async () => (stop as HTMLButtonElement).click());
    expect(handlers.stop).toHaveBeenCalledOnce(); expect(host.querySelector('[data-gui-controller-badge]')).toBeNull();
});
it('ignores its own connection metadata but still interrupts an account/profile edit', async () => {
    let began = false; let resolve!: () => void;
    handlers.connect = async (_id, scope) => {
        await scope.step(() => new Promise<void>(yes => { began = true; resolve = yes; }));
        return 'connected';
    };
    await mount(); let pending!: ReturnType<NonNullable<typeof window.__aeroftpController>['run']>;
    await act(async () => { pending = window.__aeroftpController!.run({ name: 'connect', args: { profile_id: 'fixture' }, pace: 'fast' }); });
    await until(() => began);
    await act(async () => window.dispatchEvent(new CustomEvent(PROFILES_CHANGED_EVENT, { detail: { connectionMetadata: true } })));
    expect(host.querySelector('[data-gui-controller-badge]')).not.toBeNull();
    await act(async () => window.dispatchEvent(new Event(PROFILES_CHANGED_EVENT)));
    await expect(pending).resolves.toMatchObject({ error: 'lease_interrupted' });
    await act(async () => resolve());
});

it('human trusted input wins; synthetic programmatic events cannot masquerade as a person', async () => {
    const listen = vi.spyOn(window, 'addEventListener'); await mount();
    const capture = listen.mock.calls.filter(([name]) => name === 'pointerdown').slice(-1)[0][1] as EventListener;
    await runCommittedRefresh();
    await act(async () => capture({ isTrusted: false, target: host } as unknown as Event));
    expect(host.querySelector('[data-gui-controller-badge]')).not.toBeNull();
    await act(async () => capture({ isTrusted: true, target: host } as unknown as Event));
    expect(host.querySelector('[data-gui-controller-badge]')).toBeNull();
});

it('uses the latest committed state and removes the dev global and listeners on unmount', async () => {
    await mount(); source = { ...source, locked: true };
    await act(async () => root.render(h(StrictMode, {}, h(Harness))));
    expect(window.__aeroftpController!.state().locked).toBe(true);
    await act(async () => root.unmount());
    expect(window.__aeroftpController).toBeUndefined(); expect(bridge.callbacks.size).toBe(0);
    // afterEach can safely unmount an already unmounted root.
});


it('records committed intermediate state even when a path changes back before the next request', async () => {
    await mount();
    const revision = window.__aeroftpController!.state().state_revision;
    const original = source.panels.local!.path;
    source = { ...source, panels: { ...source.panels, local: { ...source.panels.local!, path: '/intermediate' } } };
    await act(async () => root.render(h(StrictMode, {}, h(Harness))));
    source = { ...source, panels: { ...source.panels, local: { ...source.panels.local!, path: original } } };
    await act(async () => root.render(h(StrictMode, {}, h(Harness))));
    let result;
    await act(async () => { result = await window.__aeroftpController!.run({ name: 'disconnect', if_revision: revision, pace: 'fast' }); });
    expect(result).toMatchObject({ ok: false, error: 'stale_state' });
    expect(handlers.disconnect).not.toHaveBeenCalled();
});


it('accepts a satisfied minimum-timeout wait without rewriting it to invalid arguments', async () => {
    await mount();
    bridge.invoke.mockResolvedValueOnce({ remaining_ms: 90, actor: { id: 'agent:test', kind: 'aeroagent', label: 'AeroAgent' } });
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'short-wait', expires_at: Date.now() + 100, request: { name: 'wait', args: { condition: 'connected' }, timeout_ms: 100 },
    } }));
    await until(() => bridge.invoke.mock.calls.some(([name]) => name === 'gui_intent_result'));
    expect(bridge.invoke.mock.calls.find(([name]) => name === 'gui_intent_result')![1].payload)
        .toMatchObject({ ok: true, error: null, snapshot: { connected: true } });
});

it('waits for a fresh React commit when same-path refresh settles before its setters render', async () => {
    await mount();
    handlers.refresh = vi.fn(async () => {
        // Model React's pending state update: the previously committed source
        // remains idle at the same path until Harness renders the new object.
        source = { ...source, panels: { local: { ...source.panels.local!, entriesCount: 7 } } };
    });
    await act(async () => root.render(h(StrictMode, {}, h(Harness))));
    let reply;
    await act(async () => {
        reply = window.__aeroftpController!.run({ name: 'refresh', args: { panel: 'local' }, pace: 'fast' });
        await new Promise(resolve => setTimeout(resolve, 60));
    });
    expect(await reply).toMatchObject({ ok: true, snapshot: { panels: { local: { path: '/local', loading: false, entries_count: 7 } } } });
});

it('does not act after a delayed claim outlives the absolute broker expiry', async () => {
    await mount();
    let claim!: (remaining: unknown) => void;
    bridge.invoke.mockImplementationOnce(() => new Promise<unknown>(resolve => { claim = resolve; }));
    const expiresAt = Date.now() + 80;
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'delayed-expired', expires_at: expiresAt, request: { name: 'disconnect', pace: 'fast' },
    } }));
    await until(() => Date.now() > expiresAt);
    await act(async () => claim({ remaining_ms: 2000, actor: { id: 'agent:test', kind: 'aeroagent', label: 'AeroAgent' } }));
    await until(() => bridge.invoke.mock.calls.some(([name]) => name === 'gui_intent_result'));
    expect(handlers.disconnect).not.toHaveBeenCalled();
    const result = bridge.invoke.mock.calls.find(([name]) => name === 'gui_intent_result')![1];
    expect(result.payload).toMatchObject({ ok: false, error: 'gui_timeout' });
});

it('uses backend-claimed actor, not event metadata, and only releases that actor on finish', async () => {
    await mount();
    bridge.invoke.mockImplementation(async name => name === 'gui_intent_claim' ? {
        remaining_ms: 2000, actor: { id: 'gui-dev-first', kind: 'dev', label: 'Codex' },
    } : undefined);
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'claimed-actor', expires_at: Date.now() + 2000,
        actor: { id: 'forged', kind: 'dev', label: 'Spoofed' }, request: { name: 'refresh', args: { panel: 'local' } },
    } }));
    await until(() => bridge.invoke.mock.calls.some(([name]) => name === 'gui_intent_result'));
    expect(host.textContent).toContain('Codex'); expect(host.textContent).not.toContain('Spoofed');
    await act(async () => bridge.callbacks.get('gui-actor-ended')!({ payload: { actor_id: 'foreign' } }));
    expect(host.querySelector('[data-gui-controller-badge]')).not.toBeNull();
    await act(async () => bridge.callbacks.get('gui-actor-ended')!({ payload: { actor_id: 'gui-dev-first' } }));
    expect(host.querySelector('[data-gui-controller-badge]')).toBeNull();
    expect(audit).toHaveBeenCalledWith('refresh', true, 'Codex');
});

it('profile edits retain the speed lock while explicit account changes start a fresh scope', async () => {
    await mount(); await runCommittedRefresh();
    await act(async () => window.dispatchEvent(new CustomEvent(PROFILES_CHANGED_EVENT, { detail: { connectionMetadata: false } })));
    let reply;
    await act(async () => { reply = await window.__aeroftpController!.run({ name: 'show_view', args: { view: 'files' }, speed_percent: 200, pace: 'fast' }); });
    expect(reply).toMatchObject({ error: 'speed_locked' });
    await act(async () => window.dispatchEvent(new CustomEvent(PROFILES_CHANGED_EVENT, { detail: { accountChanged: true } })));
    await act(async () => { reply = await window.__aeroftpController!.run({ name: 'show_view', args: { view: 'files' }, speed_percent: 200, pace: 'fast' }); });
    expect(reply).toMatchObject({ ok: true, snapshot: { control: { speed_percent: 200 } } });
});

it('does not run a request whose dev actor ended while its claim was in flight', async () => {
    await mount();
    let claim!: (value: unknown) => void;
    bridge.invoke.mockImplementationOnce(() => new Promise<unknown>(resolve => { claim = resolve; }));
    await act(async () => bridge.callbacks.get('gui-intent')!({ payload: {
        id: 'ended-before-claim', expires_at: Date.now() + 2000, request: { name: 'disconnect', pace: 'fast' },
    } }));
    await act(async () => bridge.callbacks.get('gui-actor-ended')!({ payload: { actor_id: 'gui-dev-ended' } }));
    await act(async () => claim({ remaining_ms: 2000, actor: { id: 'gui-dev-ended', kind: 'dev', label: 'Codex' } }));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 100)); });
    expect(handlers.disconnect).not.toHaveBeenCalled();
    expect(host.querySelector('[data-gui-controller-badge]')).toBeNull();
});
