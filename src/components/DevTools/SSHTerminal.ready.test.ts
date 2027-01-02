// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement as h, StrictMode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { SSHTerminal } from './SSHTerminal';
import { requestSshShell, sendTerminalCommand } from './terminalCommands';

const backend = vi.hoisted(() => ({
    translate: (key: string, params?: Record<string, string>) => [key, ...Object.values(params ?? {})].join(' '),
    steps: [] as string[],
    registered: [] as Array<() => void>,
    refuse: false,
    opening: null as Promise<void> | null,
    writes: [] as Array<[string, unknown]>,
    spawns: 0,
    failSpawn: false,
    failListen: false,
    failWrite: false,
    type: [] as Array<(data: string) => void>,
    screens: [] as Array<{ active: { type: string; cursorX: number; cursorY: number } }>,
    openings: [] as string[],
    closed: [] as string[],
    hosts: [] as string[],
    logins: [] as Array<Record<string, unknown>>,
    keys: [] as Array<string | null | undefined>,
    notices: [] as string[],
    notes: [] as string[],
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async (command: string, args?: unknown) => {
    if (command === 'ssh_shell_resize') {
        const { cols, rows } = args as { cols: number; rows: number };
        backend.steps.push(`${command} ${cols}x${rows}`);
    } else if (command.startsWith('ssh_shell_')) backend.steps.push(command);
    if (command === 'ssh_shell_close' || command === 'pty_close') backend.closed.push((args as { sessionId: string }).sessionId);
    if (command === 'ssh_shell_open') {
        const { openingId, host, privateKeyPath } = args as { openingId: string; host: string; privateKeyPath?: string | null };
        backend.openings.push(openingId);
        backend.hosts.push(host);
        backend.logins.push(args as Record<string, unknown>);
        backend.keys.push(privateKeyPath);
        await backend.opening;
        if (backend.refuse) throw 'The server refused to open a shell';
        return 'SSH shell opened [session:ssh-shell-7]';
    }
    if (command === 'spawn_shell') {
        backend.spawns++;
        if (backend.failSpawn) throw 'no shell';
        return `Shell started [session:pty-${backend.spawns + 2}]`;
    }
    if (command === 'ssh_shell_write' || command === 'pty_write') {
        backend.writes.push([command, args]);
        if (backend.failWrite) throw 'broken pipe';
    }
    return undefined;
}) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: (event: string) => backend.failListen ? Promise.reject(new Error('no events')) : new Promise(resolve => {
    backend.registered.push(() => {
        backend.steps.push(`listening ${event}`);
        resolve(() => {});
    });
}) }));
vi.mock('../../i18n', () => ({ useTranslation: () => backend.translate }));
vi.mock('@xterm/xterm', () => ({ Terminal: class {
    options = {};
    rows = 24;
    buffer = { active: { type: 'normal', cursorX: 0, cursorY: 0, baseY: 0, getLine: () => ({ isWrapped: false, translateToString: () => '~ $ ' }) } };
    registerMarker() { return { line: this.buffer.active.cursorY, isDisposed: false, dispose() {} }; }
    constructor() { backend.screens.push(this.buffer); }
    reset() { this.buffer.active.type = 'normal'; }
    loadAddon() {}
    attachCustomKeyEventHandler() {}
    open() {}
    focus() {}
    refresh() {}
    dispose() {}
    write(text: string) { if (text.includes('executed')) backend.notes.push(text); }
    clear() { backend.steps.push('clear'); }
    writeln(line: string) {
        if (line.includes('Error')) backend.steps.push(line);
        if (/command(NotSent|Unconfirmed)/.test(line)) backend.notices.push(line);
    }
    onData(listener: (data: string) => void) { backend.type.push(listener); return { dispose() {} }; }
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
    backend.writes = [];
    backend.spawns = 0;
    backend.failSpawn = false;
    backend.failListen = false;
    backend.failWrite = false;
    backend.type = [];
    backend.screens = [];
    backend.openings = [];
    backend.closed = [];
    backend.hosts = [];
    backend.logins = [];
    backend.keys = [];
    backend.notices = [];
    backend.notes = [];
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    vi.unstubAllGlobals();
});

/** Enter in a tab, and the prompt its shell answers with on the next row. */
const enter = (tab = 0) => act(async () => { backend.type[tab]('\r'); backend.screens[tab].active.cursorY++; });

const click = async (selector: string) => {
    const button = host.querySelector<HTMLButtonElement>(selector);
    expect(button, selector).not.toBeNull();
    await act(async () => button!.click());
};

const openSshShell = async () => {
    const sshConnection = { host: 'example.test', port: 22, username: 'user' };
    await act(async () => root.render(h(SSHTerminal, { sshConnection })));
    await click('button:has(svg.lucide-globe)');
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

it('asks Rust for the password of a saved profile and sends none', async () => {
    const profileTarget = { protocol: 'sftp', providerId: null, host: 'example.test', port: 22, username: 'user', endpoint: null };
    const sshConnection = { host: 'example.test', port: 22, username: 'user', savedProfileId: 'srv-1', profileTarget };
    await act(async () => root.render(h(SSHTerminal, { sshConnection })));
    await click('button:has(svg.lucide-globe)');
    expect(backend.logins).toEqual([expect.objectContaining({ profileId: 'srv-1', useSavedCredential: true, password: null, profileTarget })]);
});

it('sends a typed password as it is and asks for no saved one', async () => {
    const sshConnection = { host: 'example.test', port: 22, username: 'user', password: 'typed' };
    await act(async () => root.render(h(SSHTerminal, { sshConnection })));
    await click('button:has(svg.lucide-globe)');
    expect(backend.logins).toEqual([expect.objectContaining({ password: 'typed', useSavedCredential: false })]);
});

// Two saved profiles can name one user of one server and hold two passwords.
it('a tab never logs in with the saved profile of another session', async () => {
    backend.refuse = true;
    const first = { host: 'example.test', port: 22, username: 'user', savedProfileId: 'srv-1' };
    await act(async () => root.render(h(SSHTerminal, { sshConnection: first })));
    await click('button:has(svg.lucide-globe)');
    await act(async () => root.render(h(SSHTerminal, { sshConnection: { ...first, savedProfileId: 'srv-2' } })));
    await click('button[title="devtools.terminalPanel.start"]');
    expect(backend.logins.map(login => login.profileId)).toEqual(['srv-1', 'srv-1']);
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

it.each(['tab', 'panel'])('cancels an opening whose %s is closed, and closes a session that opened all the same', async (closed) => {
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
    // At once, by the id the opening was given.
    expect(backend.openings[0]).toMatch(/^ssh-shell-opening-./);
    expect(backend.closed).toEqual([backend.openings[0]]);

    await act(async () => opened());
    expect(backend.steps).toEqual(['ssh_shell_open', 'ssh_shell_close', 'ssh_shell_close']);
    expect(backend.closed).toEqual([backend.openings[0], 'ssh-shell-7']);
});

it('opens no session for a tab closed while its host key is checked', async () => {
    let accept = (_accepted: boolean) => {};
    const onCheckHostKey = () => new Promise<boolean>(resolve => { accept = resolve; });
    const sshConnection = { host: 'example.test', port: 22, username: 'user' };
    await act(async () => root.render(h(SSHTerminal, { sshConnection, onCheckHostKey })));
    await click('button:has(svg.lucide-globe)');
    await act(async () => root.render(null));
    await act(async () => accept(true));
    expect(backend.steps).toEqual([]);
});

it('starts an SSH tab only on the server it was opened for', async () => {
    const at = (host: string) => ({ host, port: 22, username: 'user' });
    backend.refuse = true;
    await act(async () => root.render(h(SSHTerminal, { sshConnection: at('one.test') })));
    await click('button:has(svg.lucide-globe)');
    await act(async () => root.render(h(SSHTerminal, { sshConnection: at('two.test') })));
    await click('button[title="devtools.terminalPanel.start"]');
    expect(backend.hosts).toEqual(['one.test', 'one.test']);
    expect(backend.spawns).toBe(0);
});

describe('the SSH button of the toolbar', () => {
    const login = (host: string, privateKeyPath?: string) => ({ host, port: 22, username: 'user', privateKeyPath });
    const at = (host: string) => h(SSHTerminal, { sshConnection: login(host) });
    const ask = (host = 'one.test', key?: string) => act(async () => requestSshShell(login(host, key)));

    it('opens a shell and signs in, also as the column opens', async () => {
        requestSshShell(login('one.test'));
        await act(async () => root.render(at('one.test')));
        expect(backend.hosts).toEqual(['one.test']);
        // The column closed and opened again: asked once, opened once.
        await act(async () => root.render(null));
        await act(async () => root.render(at('one.test')));
        expect(backend.hosts).toEqual(['one.test']);
    });

    it('goes back to the shell open on this server, and tries again one that was refused', async () => {
        backend.refuse = true;
        await act(async () => root.render(at('one.test')));
        await ask();
        backend.refuse = false;
        await ask();
        expect(backend.hosts).toEqual(['one.test', 'one.test']);
        await ask();
        expect(backend.hosts).toHaveLength(2);
        await act(async () => root.render(at('two.test')));
        await ask('two.test');
        expect(backend.hosts).toEqual(['one.test', 'one.test', 'two.test']);
    });

    it('opens a shell of its own for another key of the same user', async () => {
        const as = (key: string) => h(SSHTerminal, { sshConnection: login('one.test', key) });
        await act(async () => root.render(as('/keys/backup')));
        await ask('one.test', '/keys/backup');
        await act(async () => root.render(as('/keys/admin')));
        await ask('one.test', '/keys/admin');
        expect(backend.hosts).toHaveLength(2);
        await act(async () => root.render(as('/keys/backup')));
        await ask('one.test', '/keys/backup');
        expect(backend.hosts).toHaveLength(2);
    });

    it('tries a refused tab again with its own key, not the one of the present connection', async () => {
        const as = (key: string) => h(SSHTerminal, { sshConnection: login('one.test', key) });
        backend.refuse = true;
        await act(async () => root.render(as('/keys/backup')));
        await ask('one.test', '/keys/backup');
        backend.refuse = false;
        await act(async () => root.render(as('/keys/admin')));
        await click('button:has(svg.lucide-play)');
        expect(backend.keys).toEqual(['/keys/backup', '/keys/backup']);
    });

    it('opens nothing when the panel moved to another server before the column opened', async () => {
        requestSshShell(login('one.test'));
        await act(async () => root.render(at('two.test')));
        expect(backend.hosts).toEqual([]);
    });

    it('opens nothing on a server without SSH', async () => {
        await act(async () => root.render(h(SSHTerminal, {})));
        await ask();
        expect(backend.hosts).toEqual([]);
    });

    it.each([[5000, [], 1], [1000, ['one.test'], 0]])('says once that a shell found no column, and does not open it later (%s ms)', async (after, hosts, notices) => {
        vi.useFakeTimers();
        const notSent = vi.fn();
        window.addEventListener('terminal-command-not-sent', notSent);
        try {
            // Pressed twice: one request, one notice.
            requestSshShell(login('one.test'));
            requestSshShell(login('one.test'));
            await act(async () => { await vi.advanceTimersByTimeAsync(after); });
            await act(async () => root.render(at('one.test')));
            await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
            expect(backend.hosts).toEqual(hosts);
            expect(notSent).toHaveBeenCalledTimes(notices);
            if (notices) expect((notSent.mock.calls[0][0] as CustomEvent).detail).toEqual({ shown: false });
        } finally {
            window.removeEventListener('terminal-command-not-sent', notSent);
            vi.useRealTimers();
        }
    });
});

const runCommand = async (detail: { command: string; insertOnly?: boolean; local?: boolean }) => {
    await act(async () => sendTerminalCommand(detail));
};
const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(2000); });
const written = () => backend.writes.filter(([, args]) => (args as { data: string }).data.includes('uname'));

it.each([[false, 'uname\n'], [true, 'uname']])('runs a command in the tab in view once it opens, on no other machine (insert only: %s)', async (insertOnly, data) => {
    vi.useFakeTimers();
    try {
        // A local terminal is connected, but the SSH tab, still opening, is the
        // one in view.
        await act(async () => root.render(h(SSHTerminal, { sshConnection: { host: 'example.test', port: 22, username: 'user' } })));
        await click('button:has(svg.lucide-plus)');
        await click('button[title="devtools.terminalPanel.start"]');
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        let opened = () => {};
        backend.opening = new Promise(resolve => { opened = resolve; });
        await click('button:has(svg.lucide-globe)');
        await runCommand({ command: 'uname', insertOnly });
        await settle();
        expect(written()).toEqual([]);
        expect(backend.spawns).toBe(1);

        await act(async () => opened());
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        expect(written()).toEqual([['ssh_shell_write', { sessionId: 'ssh-shell-7', data }]]);
        expect(backend.notices).toEqual([]);
    } finally {
        vi.useRealTimers();
    }
});

it('runs a command only in the local tab created for it', async () => {
    vi.useFakeTimers();
    try {
        await openSshShell();
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await click('button:has(svg.lucide-plus)');
        await runCommand({ command: 'uname' });
        expect(backend.spawns).toBe(1);
        // Back on the connected SSH tab before the local one listens.
        await act(async () => host.querySelectorAll<SVGElement>('svg.lucide-globe')[0].closest('div')!.click());
        await settle();
        expect(written()).toEqual([]);
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data: 'uname\n' }]]);
    } finally {
        vi.useRealTimers();
    }
});

it.each(['refused', 'closed'])('sends a command for an SSH tab that is %s nowhere, and says so', async (state) => {
    vi.useFakeTimers();
    const notSent = vi.fn();
    window.addEventListener('terminal-command-not-sent', notSent);
    try {
        let opened = () => {};
        backend.refuse = true;
        backend.opening = new Promise(resolve => { opened = resolve; });
        await openSshShell();
        if (state === 'refused') await runCommand({ command: 'uname\n\x1b[2J-a' });
        await act(async () => opened());
        if (state === 'closed') await runCommand({ command: 'uname\n\x1b[2J-a' });
        await settle();
        expect(written()).toEqual([]);
        expect(backend.spawns).toBe(0);
        expect(backend.steps.filter(step => step === 'ssh_shell_open')).toHaveLength(1);
        // Without the command: it can hold a secret.
        expect(backend.notices).toEqual(['\x1b[33mdevtools.terminalPanel.commandNotSent\x1b[0m']);
        expect(notSent.mock.calls.map(([event]) => event.detail)).toEqual([{ shown: true, unconfirmed: false }]);
    } finally {
        window.removeEventListener('terminal-command-not-sent', notSent);
        vi.useRealTimers();
    }
});

it('closes a shell whose output cannot be listened to, and says its command did not run', async () => {
    vi.useFakeTimers();
    try {
        backend.failListen = true;
        await act(async () => root.render(h(SSHTerminal, {})));
        await runCommand({ command: 'uname' });
        await settle();
        expect(backend.closed).toEqual(['pty-3']);
        expect(backend.notices).toHaveLength(1);
        expect(written()).toEqual([]);
        expect(backend.spawns).toBe(1);

        // The tab can be started again and takes commands again.
        backend.failListen = false;
        await click('button[title="devtools.terminalPanel.start"]');
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await runCommand({ command: 'uname' });
        await settle();
        expect(written()).toHaveLength(1);
    } finally {
        vi.useRealTimers();
    }
});

it('drops a queued command whose shell fails to open, without trying again', async () => {
    vi.useFakeTimers();
    try {
        backend.failSpawn = true;
        await act(async () => root.render(h(SSHTerminal, {})));
        await runCommand({ command: 'uname' });
        await settle();
        expect(backend.spawns).toBe(1);
        expect(backend.notices).toHaveLength(1);

        backend.failSpawn = false;
        await click('button[title="devtools.terminalPanel.start"]');
        await act(async () => backend.registered[0]());
        await settle();
        expect(backend.spawns).toBe(2);
        expect(written()).toEqual([]);
    } finally {
        vi.useRealTimers();
    }
});

it('never sends a command to a connected SSH tab that is not the active one', async () => {
    vi.useFakeTimers();
    try {
        await openSshShell();
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        // A new local tab, not started, is the active one.
        await click('button:has(svg.lucide-plus)');
        await runCommand({ command: 'uname' });
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data: 'uname\n' }]]);

        // Back on the SSH tab, the command goes there: it is what the user sees.
        backend.writes = [];
        const tabs = host.querySelectorAll<SVGElement>('svg.lucide-globe');
        await act(async () => tabs[0].closest('div')!.click());
        await runCommand({ command: 'uname' });
        expect(written()).toEqual([['ssh_shell_write', { sessionId: 'ssh-shell-7', data: 'uname\n' }]]);

        // And from a local tab that is not started, to that one: the other
        // local tab, out of view, may be running anything.
        backend.writes = [];
        await click('button:has(svg.lucide-plus)');
        await runCommand({ command: 'uname' });
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        expect(written()).toEqual([['pty_write', { sessionId: 'pty-4', data: 'uname\n' }]]);
        expect(backend.spawns).toBe(2);
    } finally {
        vi.useRealTimers();
    }
});

it.each(['opening', 'closed', 'connected'])('gives a command for this machine to a local tab when the SSH tab in view is %s', async (state) => {
    vi.useFakeTimers();
    try {
        let opened = () => {};
        backend.refuse = state === 'closed';
        if (state === 'opening') backend.opening = new Promise(resolve => { opened = resolve; });
        await openSshShell();
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await runCommand({ command: 'bash uname.sh', insertOnly: true, local: true });
        await act(async () => opened());
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data: 'bash uname.sh' }]]);
        expect(backend.notices).toEqual([]);
    } finally {
        vi.useRealTimers();
    }
});

it('starts a restarted shell again, in its own tab', async () => {
    vi.useFakeTimers();
    try {
        await openSshShell();
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        await click('button[title="devtools.terminalPanel.restart"]');
        // Another tab comes into view before the restart.
        await click('button:has(svg.lucide-plus)');
        await settle();
        expect(backend.closed).toEqual(['ssh-shell-7']);
        expect(backend.openings).toHaveLength(2);
        expect(backend.spawns).toBe(0);
    } finally {
        vi.useRealTimers();
    }
});

it('runs commands in the order they were given while the shell gets ready', async () => {
    vi.useFakeTimers();
    try {
        await act(async () => root.render(h(SSHTerminal, {})));
        await runCommand({ command: 'uname 1' });
        // The shell is open now, but does not listen yet.
        await runCommand({ command: 'uname 2' });
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await runCommand({ command: 'uname 3' });
        await settle();
        await runCommand({ command: 'uname 4' });
        expect(written().map(([, args]) => (args as { data: string }).data)).toEqual(['uname 1\n', 'uname 2\n', 'uname 3\n', 'uname 4\n']);
        expect(backend.spawns).toBe(1);
    } finally {
        vi.useRealTimers();
    }
});

it('runs a command sent before the panel was shown, once', async () => {
    vi.useFakeTimers();
    const notSent = vi.fn();
    window.addEventListener('terminal-command-not-sent', notSent);
    try {
        await runCommand({ command: 'uname' });
        await act(async () => root.render(h(SSHTerminal, {})));
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        await settle();
        expect(backend.spawns).toBe(1);
        expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data: 'uname\n' }]]);
        expect(notSent).not.toHaveBeenCalled();
    } finally {
        window.removeEventListener('terminal-command-not-sent', notSent);
        vi.useRealTimers();
    }
});

it.each(['before the panel was shown', 'at the same moment'])('runs two commands sent %s in order, once, in one tab', async (when) => {
    vi.useFakeTimers();
    try {
        const sendBoth = () => {
            sendTerminalCommand({ command: 'uname 1' });
            sendTerminalCommand({ command: 'uname 2' });
        };
        if (when === 'before the panel was shown') sendBoth();
        await act(async () => root.render(h(SSHTerminal, {})));
        if (when === 'at the same moment') await act(async () => sendBoth());
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        await settle();
        await settle();
        expect(host.querySelectorAll('span.font-mono.whitespace-nowrap')).toHaveLength(1);
        expect(backend.spawns).toBe(1);
        expect(written()).toEqual(['uname 1\n', 'uname 2\n'].map(data => ['pty_write', { sessionId: 'pty-3', data }]));
    } finally {
        vi.useRealTimers();
    }
});

it('gives up a command whose panel never opens, and does not run it later', async () => {
    vi.useFakeTimers();
    const notSent = vi.fn();
    window.addEventListener('terminal-command-not-sent', notSent);
    try {
        await runCommand({ command: 'uname' });
        await settle();
        await settle();
        expect(notSent).toHaveBeenCalledTimes(1);
        expect((notSent.mock.calls[0][0] as CustomEvent).detail).toEqual({ shown: false });
        await act(async () => root.render(h(SSHTerminal, {})));
        await settle();
        expect(backend.spawns).toBe(0);
    } finally {
        window.removeEventListener('terminal-command-not-sent', notSent);
        vi.useRealTimers();
    }
});

/** The panel with one local shell, open and settled, and whoever listens for failures. */
const withLocalShell = async (run: (failures: () => unknown[]) => Promise<void>) => {
    vi.useFakeTimers();
    const failed = vi.fn();
    window.addEventListener('terminal-command-not-sent', failed);
    try {
        await act(async () => root.render(h(SSHTerminal, {})));
        await click('button:has(svg.lucide-plus)');
        await click('button[title="devtools.terminalPanel.start"]');
        await listenAndSettle();
        await run(() => failed.mock.calls.map(([event]) => event.detail));
    } finally {
        window.removeEventListener('terminal-command-not-sent', failed);
        vi.useRealTimers();
    }
};
const listenAndSettle = async () => {
    await act(async () => backend.registered.splice(0).forEach(register => register()));
    await settle();
};
const openSshTab = async () => {
    await act(async () => root.render(h(SSHTerminal, { sshConnection: { host: 'example.test', port: 22, username: 'user' } })));
    await click('button:has(svg.lucide-globe)');
};
const script = { command: 'bash uname.sh', insertOnly: true, local: true };

it('types a local script into the local shell nobody has used', () => withLocalShell(async () => {
    await runCommand(script);
    expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data: 'bash uname.sh' }]]);
    expect(backend.spawns).toBe(1);
}));

it.each([
    ['a cursor position', '\x1b[24;80R', 'pty-3'],
    ['device attributes', '\x1b[?1;2c', 'pty-3'],
    ['a focus report', '\x1b[I', 'pty-3'],
    ['a color', '\x1b]11;rgb:1a1a/1b1b/2626\x1b\\', 'pty-3'],
    ['a letter', 'v', 'pty-4'],
    ['an arrow key', '\x1b[A', 'pty-4'],
    ['a reply and a letter', '\x1b[24;80Rv', 'pty-4'],
])('tells what xterm answers by itself from what the user types: %s', (_what, data, sessionId) => withLocalShell(async () => {
    await act(async () => backend.type[0](data));
    // The shell gets it either way.
    expect(backend.writes).toContainEqual(['pty_write', { sessionId: 'pty-3', data }]);
    await openSshTab();
    await runCommand(script);
    await listenAndSettle();
    expect(written()).toEqual([['pty_write', { sessionId, data: 'bash uname.sh' }]]);
}));

it('types nothing into a used local tab out of view, which may run another program', () => withLocalShell(async () => {
    await act(async () => backend.type[0]('python\r'));
    await openSshTab();
    await runCommand(script);
    await listenAndSettle();
    expect(written()).toEqual([['pty_write', { sessionId: 'pty-4', data: 'bash uname.sh' }]]);
    expect(backend.spawns).toBe(2);
}));

it('types a local script into the tab in view, used and back at its prompt', () => withLocalShell(async () => {
    await act(async () => backend.type[0]('cd scripts'));
    await enter();
    await runCommand(script);
    expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data: 'bash uname.sh' }]]);
    expect(backend.spawns).toBe(1);
}));

it.each([
    ['a text to review', script, 'bash uname.sh'],
    ['a command', { command: 'uname' }, 'uname\n'],
])('gives %s to another local tab while a program has the whole screen', (_what, request, data) => withLocalShell(async () => {
    backend.screens[0].active.type = 'alternate';
    await runCommand(request);
    await listenAndSettle();
    expect(written()).toEqual([['pty_write', { sessionId: 'pty-4', data }]]);
}));

it.each([false, true])('sends a command once to the SSH tab in view while a program has the whole screen, often tmux (write fails: %s)', async (fails) => {
    vi.useFakeTimers();
    const failed = vi.fn();
    try {
        window.addEventListener('terminal-command-not-sent', failed);
        await openSshShell();
        await listenAndSettle();
        backend.screens[0].active.type = 'alternate';
        backend.failWrite = fails;
        await runCommand({ command: 'uname' });
        await settle();
        expect(written()).toEqual([['ssh_shell_write', { sessionId: 'ssh-shell-7', data: 'uname\n' }]]);
        expect(backend.spawns).toBe(0);
        // Not over the program's screen: the panel says it.
        expect(backend.notices).toEqual([]);
        expect(failed.mock.calls.map(([event]) => event.detail)).toEqual(fails ? [{ shown: false, unconfirmed: true }] : []);
    } finally {
        window.removeEventListener('terminal-command-not-sent', failed);
        vi.useRealTimers();
    }
});

it.each([['normal', 1], ['alternate', 0]])('notes what the agent ran, but not over the screen of a program (%s)', (type, notes) => withLocalShell(async () => {
    backend.screens[0].active.type = type;
    await act(async () => sendTerminalCommand({ command: 'uname', displayOnly: true }));
    expect(backend.notes).toHaveLength(notes);
    expect(written()).toEqual([]);
}));

it('joins no command to a text nobody has submitted in an SSH tab, and says so', async () => {
    vi.useFakeTimers();
    const failed = vi.fn();
    window.addEventListener('terminal-command-not-sent', failed);
    try {
        await openSshShell();
        await listenAndSettle();
        await runCommand({ command: 'uname 1', insertOnly: true });
        await runCommand({ command: 'uname 2' });
        expect(written().map(([, args]) => (args as { data: string }).data)).toEqual(['uname 1']);
        // Said by the panel: a notice in the terminal would hide the text.
        expect(backend.notices).toEqual([]);
        expect(failed.mock.calls.map(([event]) => event.detail)).toEqual([{ shown: false, lineNotEmpty: true }]);
    } finally {
        window.removeEventListener('terminal-command-not-sent', failed);
        vi.useRealTimers();
    }
});

const refused = { shown: false, lineNotEmpty: true };

it.each([
    ['a command', { command: 'uname' }, 'uname\n'],
    ['a text to review', { command: 'bash uname.sh', insertOnly: true, local: true }, 'bash uname.sh'],
])('joins %s to no line typed by hand, and sends it once the line is cleared', (_what, request, data) => withLocalShell(async (failures) => {
    await act(async () => { for (const key of 'rm -rf build/') backend.type[0](key); });
    await runCommand(request);
    await listenAndSettle();
    expect(written()).toEqual([]);
    expect(backend.spawns).toBe(1);
    // Not in the terminal, where it would hide the line.
    expect(backend.notices).toEqual([]);
    expect(failures()).toEqual([refused]);

    await act(async () => backend.type[0]('\x03'));
    await runCommand(request);
    expect(written()).toEqual([['pty_write', { sessionId: 'pty-3', data }]]);
    expect(failures()).toHaveLength(1);
}));

it('joins no command to a line typed by hand in an SSH tab', async () => {
    vi.useFakeTimers();
    const failed = vi.fn();
    window.addEventListener('terminal-command-not-sent', failed);
    try {
        await openSshShell();
        await listenAndSettle();
        await act(async () => backend.type[0]('rm -rf build/'));
        await runCommand({ command: 'uname' });
        expect(written()).toEqual([]);
        expect(failed.mock.calls.map(([event]) => event.detail)).toEqual([refused]);
        await enter();
        await runCommand({ command: 'uname' });
        expect(written()).toEqual([['ssh_shell_write', { sessionId: 'ssh-shell-7', data: 'uname\n' }]]);
    } finally {
        window.removeEventListener('terminal-command-not-sent', failed);
        vi.useRealTimers();
    }
});

it.each([['', 1], ['rm -rf build/', 0]])('clears the screen of a new shell only at an empty prompt (typed: "%s")', async (typed, clears) => {
    vi.useFakeTimers();
    try {
        await act(async () => root.render(h(SSHTerminal, {})));
        await click('button:has(svg.lucide-plus)');
        await click('button[title="devtools.terminalPanel.start"]');
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        if (typed) await act(async () => backend.type[0](typed));
        await settle();
        expect(backend.writes.filter(([, args]) => /^(clear|cls)/.test((args as { data: string }).data))).toHaveLength(clears);
    } finally {
        vi.useRealTimers();
    }
});

it('takes commands again in a tab restarted out of a program', () => withLocalShell(async () => {
    backend.screens[0].active.type = 'alternate';
    await click('button[title="devtools.terminalPanel.restart"]');
    await settle();
    await listenAndSettle();
    await runCommand({ command: 'uname' });
    await listenAndSettle();
    // The second shell, in the same tab.
    expect(written()).toEqual([['pty_write', { sessionId: 'pty-4', data: 'uname\n' }]]);
    expect(host.querySelectorAll('span.font-mono.whitespace-nowrap')).toHaveLength(1);
}));

it('does not put a text to review behind a command that waits', async () => {
    vi.useFakeTimers();
    try {
        await act(async () => root.render(h(SSHTerminal, {})));
        await runCommand({ command: 'uname' });
        await runCommand(script);
        await listenAndSettle();
        await listenAndSettle();
        expect(new Set(written().map(([, args]) => (args as { sessionId: string }).sessionId)).size).toBe(2);
    } finally {
        vi.useRealTimers();
    }
});

it('runs a command apart from a text nobody has submitted, and after it once submitted', () => withLocalShell(async () => {
    await runCommand(script);
    // Edited, and a pasted line break: still not submitted.
    await act(async () => { backend.type[0](' -x'); backend.type[0]('\x1b[200~a\rb\x1b[201~'); });
    await runCommand({ command: 'uname 1' });
    await listenAndSettle();
    expect(written().map(([, args]) => args)).toEqual([
        { sessionId: 'pty-3', data: 'bash uname.sh' },
        { sessionId: 'pty-4', data: 'uname 1\n' },
    ]);

    await act(async () => host.querySelectorAll<HTMLElement>('span.font-mono.whitespace-nowrap')[0].click());
    await enter();
    await runCommand({ command: 'uname 2' });
    expect(written()[2]).toEqual(['pty_write', { sessionId: 'pty-3', data: 'uname 2\n' }]);
}));

it('keeps a script and a command given together in two shells', async () => {
    vi.useFakeTimers();
    try {
        await act(async () => root.render(h(SSHTerminal, {})));
        await act(async () => { sendTerminalCommand(script); sendTerminalCommand({ command: 'uname' }); });
        await listenAndSettle();
        await listenAndSettle();
        expect(written().map(([, args]) => (args as { data: string }).data).sort()).toEqual(['bash uname.sh', 'uname\n']);
        expect(new Set(written().map(([, args]) => (args as { sessionId: string }).sessionId)).size).toBe(2);
    } finally {
        vi.useRealTimers();
    }
});

it('refuses a text to review that would submit itself', () => withLocalShell(async (failures) => {
    await runCommand({ command: 'uname\n', insertOnly: true, local: true });
    expect(written()).toEqual([]);
    expect(failures()).toEqual([{ shown: true, unconfirmed: false }]);
}));

it('says a failed write may have arrived, and never repeats the command', () => withLocalShell(async (failures) => {
    backend.failWrite = true;
    await runCommand({ command: 'uname --token=not-a-real-secret' });
    expect(backend.notices).toEqual(['\x1b[33mdevtools.terminalPanel.commandUnconfirmed\x1b[0m']);
    expect(failures()).toEqual([{ shown: true, unconfirmed: true }]);
    // Once: part of it may have run.
    expect(written()).toHaveLength(1);
}));

it.each(['tab', 'panel'])('reports a waiting command once when its %s is closed', async (closed) => {
    vi.useFakeTimers();
    const failed = vi.fn();
    window.addEventListener('terminal-command-not-sent', failed);
    try {
        await act(async () => root.render(h(StrictMode, null, h(SSHTerminal, {}))));
        await runCommand({ command: 'uname' });
        await act(async () => backend.registered.splice(0).forEach(register => register()));
        expect(failed).not.toHaveBeenCalled();
        if (closed === 'tab') await click('button:has(svg.lucide-x)');
        else await act(async () => root.render(null));
        await settle();
        expect(failed.mock.calls.map(([event]) => event.detail.shown)).toEqual([false]);
        expect(backend.notices).toEqual([]);
        expect(written()).toEqual([]);
    } finally {
        window.removeEventListener('terminal-command-not-sent', failed);
        vi.useRealTimers();
    }
});
