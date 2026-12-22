// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { SSHTerminal } from './SSHTerminal';

const backend = vi.hoisted(() => ({
    steps: [] as string[],
    registered: [] as Array<() => void>,
    refuse: false,
    opening: null as Promise<void> | null,
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args?: { cols?: number; rows?: number }) => {
    if (command === 'ssh_shell_resize') backend.steps.push(`${command} ${args?.cols}x${args?.rows}`);
    else if (command.startsWith('ssh_shell_')) backend.steps.push(command);
    if (command === 'ssh_shell_open') {
        await backend.opening;
        if (backend.refuse) throw 'The server refused to open a shell';
        return 'SSH shell opened [session:ssh-shell-7]';
    }
    return undefined;
}) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: (event: string) => new Promise(resolve => {
    backend.registered.push(() => {
        backend.steps.push(`listening ${event}`);
        resolve(() => {});
    });
}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('@xterm/xterm', () => ({ Terminal: class {
    options = {};
    rows = 24;
    loadAddon() {}
    attachCustomKeyEventHandler() {}
    open() {}
    focus() {}
    refresh() {}
    dispose() {}
    write() {}
    clear() { backend.steps.push('clear'); }
    writeln(line: string) { if (line.includes('Error')) backend.steps.push(line); }
    onData() { return { dispose() {} }; }
} }));
vi.mock('@xterm/addon-fit', () => ({ FitAddon: class { fit() {} proposeDimensions() { return { cols: 132, rows: 40 }; } } }));
vi.mock('@xterm/addon-web-links', () => ({ WebLinksAddon: class {} }));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
    backend.steps = [];
    backend.registered = [];
    backend.refuse = false;
    backend.opening = null;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    vi.unstubAllGlobals();
});

const click = async (selector: string) => {
    const button = host.querySelector<HTMLButtonElement>(selector);
    expect(button, selector).not.toBeNull();
    await act(async () => button!.click());
};

const openSshShell = async () => {
    const sshConnection = { host: 'example.test', port: 22, username: 'user' };
    await act(async () => root.render(h(SSHTerminal, { sshConnection })));
    await click('button:has(svg.lucide-globe)');
    await click('button[title="devtools.terminalPanel.start"]');
};

it('reports ready only once both listeners are registered and the screen is cleared', async () => {
    await openSshShell();
    expect(backend.steps).toEqual(['ssh_shell_open', 'clear']);

    await act(async () => backend.registered[0]());
    expect(backend.steps).not.toContain('ssh_shell_ready');

    await act(async () => backend.registered[1]());
    expect(backend.steps).toEqual([
        'ssh_shell_open',
        'clear',
        'listening pty-output-ssh-shell-7',
        'listening ssh-shell-closed-ssh-shell-7',
        // Before the prompt is let through, so it is drawn at this size.
        'ssh_shell_resize 132x40',
        'ssh_shell_ready',
    ]);
});

it('shows a refused shell as an error and offers to start again', async () => {
    backend.refuse = true;
    await openSshShell();
    expect(backend.steps[backend.steps.length - 1]).toContain('The server refused to open a shell');
    expect(backend.steps).not.toContain('ssh_shell_ready');
    expect(host.querySelector<HTMLButtonElement>('button[title="devtools.terminalPanel.start"]')!.disabled).toBe(false);
});

it('closes the SSH session of a connected tab when the panel goes away', async () => {
    await openSshShell();
    await act(async () => root.render(null));
    expect(backend.steps.filter(step => step === 'ssh_shell_close')).toHaveLength(1);
});

it.each(['tab', 'panel'])('closes a session whose %s was closed while it was opening', async (closed) => {
    let opened = () => {};
    backend.opening = new Promise(resolve => { opened = resolve; });
    await openSshShell();
    expect(backend.steps).toEqual(['ssh_shell_open']);
    if (closed === 'tab') {
        // The X of the last tab, the SSH one.
        const closers = host.querySelectorAll<SVGElement>('svg.lucide-x');
        await act(async () => closers[closers.length - 1].closest('button')!.click());
    } else {
        await act(async () => root.render(null));
    }
    await act(async () => opened());
    expect(backend.steps).toEqual(['ssh_shell_open', 'ssh_shell_close']);
});
