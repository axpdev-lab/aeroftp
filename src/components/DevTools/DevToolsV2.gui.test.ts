// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { act, createElement as h, useEffect } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { beforeEach, afterEach, expect, it, vi } from 'vitest';
import { DevToolsV2 } from './DevToolsV2';
import { receiveTerminalCommands, type TerminalRequest } from './terminalCommands';
import type { ToolsControl } from '../../gui/toolsWorkspace';
const counts = vi.hoisted(() => ({ terminalMount: 0, terminalUnmount: 0 }));
const received: TerminalRequest[] = [];
vi.mock('./SSHTerminal', () => ({ SSHTerminal: () => {
    useEffect(() => {
        counts.terminalMount++;
        const stop = receiveTerminalCommands(request => received.push(request));
        return () => { counts.terminalUnmount++; stop(); };
    }, []);
    return h('div', { 'data-terminal': true }, 'ARTIFICIAL-TERMINAL-OUTPUT');
} }));
vi.mock('./CodeEditor', () => ({ CodeEditor: () => h('div', {}, 'ARTIFICIAL-EDITOR-CONTENT') }));
vi.mock('./AIChat', () => ({ AIChat: () => h('div', {}, 'ARTIFICIAL-CHAT-CONTENT') }));
vi.mock('../CyberToolsPanel', () => ({ CyberToolsPanel: () => h('div', {}, 'ARTIFICIAL-SECURITY-CONTENT') }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('@tauri-apps/plugin-fs', () => ({ readTextFile: vi.fn() }));
let root: Root, host: HTMLDivElement, control: ToolsControl | null;
const metadata = vi.fn();
const onClose = vi.fn();
const register = (next: ToolsControl) => { control = next; return () => { if (control === next) control = null; }; };
const render = (isOpen: boolean) => root.render(h(DevToolsV2, { isOpen, previewFile: null, onClose,
    registerGuiTools: register, onGuiToolsState: metadata }));
beforeEach(async () => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
    window.innerWidth = 1024; counts.terminalMount = 0; counts.terminalUnmount = 0; received.length = 0;
    metadata.mockClear(); onClose.mockClear(); control = null;
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
    await act(async () => render(false));
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); vi.unstubAllGlobals(); });
it('registers before the first workspace mount and reports actual committed panels', async () => {
    expect(control).not.toBeNull();
    await act(async () => { control!.ensure('terminal'); render(true); });
    expect(metadata).toHaveBeenLastCalledWith({ open: true, protected: false, visible_panels: ['editor', 'terminal'] });
    expect(host.querySelector('[data-terminal]')).not.toBeNull();
    expect(JSON.stringify(metadata.mock.calls)).not.toMatch(/ARTIFICIAL/);
});
it('ensures another panel without destroying a live terminal; workspace hide/reopen preserves it', async () => {
    await act(async () => { control!.ensure('terminal'); render(true); });
    await act(async () => control!.ensure('agent'));
    expect(metadata).toHaveBeenLastCalledWith({ open: true, protected: false, visible_panels: ['editor', 'terminal', 'agent'] });
    expect(counts).toEqual({ terminalMount: 1, terminalUnmount: 0 });
    await act(async () => { control!.close(); render(false); });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(metadata).toHaveBeenLastCalledWith({ open: false, protected: false, visible_panels: [] });
    await act(async () => render(true));
    expect(counts).toEqual({ terminalMount: 1, terminalUnmount: 0 });
});
it('rechecks a human-enabled Security panel and refuses agent open/close without clearing it', async () => {
    await act(async () => render(true));
    const security = [...host.querySelectorAll('button')].find(button => button.title === 'cyberTools.title')!;
    expect(security).toBeTruthy();
    await act(async () => security.click());
    expect(metadata.mock.lastCall![0].protected).toBe(true);
    expect(() => control!.ensure('agent')).toThrow(); expect(() => control!.close()).toThrow();
    expect(onClose).not.toHaveBeenCalled();
    expect(host.textContent).toContain('ARTIFICIAL-SECURITY-CONTENT');
});

const dropScript = async (path: string) => {
    const button = [...host.querySelectorAll('button')].find(b => b.title === 'devtools.toggleTerminal')!;
    const drop = new Event('drop', { bubbles: true, cancelable: true });
    Object.defineProperty(drop, 'dataTransfer', { value: { getData: (type: string) => type === 'text/plain' ? path : '' } });
    await act(async () => { button.dispatchEvent(drop); });
};
it('gives a script dropped on the hidden terminal to this machine once the column shows', async () => {
    await act(async () => render(true));
    expect(host.querySelector('[data-terminal]')).toBeNull();
    await dropScript('/home/user/deploy.sh');
    expect(host.querySelector('[data-terminal]')).not.toBeNull();
    expect(received).toEqual([{ command: "bash '/home/user/deploy.sh'", insertOnly: true, local: true }]);
    expect(host.textContent).toContain('commandInsertedReview');
});
it('takes the inserted message back when the terminal could not insert the command', async () => {
    await act(async () => render(true));
    await dropScript('/home/user/deploy.sh');
    expect(host.textContent).toContain('commandInsertedReview');
    await act(async () => { window.dispatchEvent(new CustomEvent('terminal-command-not-sent', { detail: { shown: true } })); });
    expect(host.textContent).not.toContain('commandInsertedReview');
});
it('says the command was not sent when there is no room for the terminal', async () => {
    vi.useFakeTimers();
    try {
        await act(async () => { window.innerWidth = 500; render(true); window.dispatchEvent(new Event('resize')); });
        await dropScript('/home/user/deploy.sh');
        expect(host.querySelector('[data-terminal]')).toBeNull();
        await act(async () => { vi.advanceTimersByTime(3000); });
        expect(host.textContent).not.toContain('commandInsertedReview');
        expect(host.textContent).toContain('commandNotSent');
        expect(received).toEqual([]);
    } finally {
        vi.useRealTimers();
    }
});
it.each([[false, 'commandNotSent'], [true, 'commandUnconfirmed']])('says it when no terminal can (unconfirmed: %s)', async (unconfirmed, notice) => {
    await act(async () => render(true));
    await dropScript('/home/user/deploy.sh');
    await act(async () => { window.dispatchEvent(new CustomEvent('terminal-command-not-sent', { detail: { shown: false, unconfirmed } })); });
    expect(host.textContent).toContain(notice);
    expect(host.textContent).not.toContain('deploy.sh');
});
it('says that the prompt holds text, and how to clear it', async () => {
    await act(async () => render(true));
    await act(async () => { window.dispatchEvent(new CustomEvent('terminal-command-not-sent', { detail: { shown: false, lineNotEmpty: true } })); });
    const notice = host.querySelector('[role="status"]')!;
    expect(notice.textContent).toContain('lineNotEmpty');
    // Dark text on a light ground without the dark theme: it was pale on pale.
    expect(notice.className).toMatch(/(^| )text-amber-900( |$)/);
    expect(notice.className).toMatch(/(^| )bg-amber-50( |$)/);
});
it('takes no command from a drag, only the path of a script', async () => {
    await act(async () => render(true));
    const button = [...host.querySelectorAll('button')].find(b => b.title === 'devtools.toggleTerminal')!;
    const drop = async (data: Record<string, string>) => {
        const event = new Event('drop', { bubbles: true, cancelable: true });
        Object.defineProperty(event, 'dataTransfer', { value: { getData: (type: string) => data[type] ?? '' } });
        await act(async () => { button.dispatchEvent(event); });
    };
    await drop({ 'application/x-aeroftp-terminal-command': 'uname\n' });
    await drop({ 'application/x-aeroftp-terminal-command': 'uname\n', 'text/plain': '/home/user/notes.txt' });
    expect(received).toEqual([]);
    await drop({ 'application/x-aeroftp-terminal-command': 'uname\n', 'text/plain': '/home/user/deploy.sh' });
    expect(received).toEqual([{ command: "bash '/home/user/deploy.sh'", insertOnly: true, local: true }]);
});
