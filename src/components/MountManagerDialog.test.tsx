// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

// @vitest-environment jsdom

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { invoke } from '@tauri-apps/api/core';

vi.mock('@tauri-apps/api/core', () => ({
    invoke: vi.fn(),
}));

vi.mock('../i18n', () => ({
    useTranslation: () => (key: string) => key,
}));

vi.mock('../utils/serverProfileStore', () => ({
    loadSavedServerProfiles: vi.fn(async () => []),
}));

import { MountManagerDialog } from './MountManagerDialog';
import { loadSavedServerProfiles } from '../utils/serverProfileStore';

const mockedInvoke = vi.mocked(invoke);

const SAMPLE_MOUNT = {
    config: {
        id: 'mnt-autostart-1',
        name: 'Office Drive',
        profile: 'office',
        remote_path: '/',
        mountpoint: '/tmp/office',
        read_only: false,
        cache_ttl: 30,
        allow_other: false,
        auto_start: true,
        created_at: '2026-01-01T00:00:00Z',
    },
    status: {
        id: 'mnt-autostart-1',
        state: 'stopped' as const,
        pid: null,
        started_at: null,
        error: null,
    },
};

describe('MountManagerDialog handleDelete (7AWzYE)', () => {
    let container: HTMLDivElement;
    let root: Root;

    beforeEach(() => {
        (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT =
            true;
        container = document.createElement('div');
        document.body.appendChild(container);
        root = createRoot(container);
        mockedInvoke.mockReset();
        vi.spyOn(window, 'confirm').mockReturnValue(true);
    });

    afterEach(async () => {
        await act(async () => {
            root.unmount();
        });
        container.remove();
        vi.restoreAllMocks();
    });

    it('preserves autostart when deletion is refused and removes it on successful retry', async () => {
        const calls: string[] = [];
        let deleteAttempt = 0;

        mockedInvoke.mockImplementation(async (cmd: string) => {
            calls.push(cmd);
            if (cmd === 'mount_list') {
                return {
                    storage_mode: 'sidecar',
                    mounts: deleteAttempt >= 2 ? [] : [SAMPLE_MOUNT],
                };
            }
            if (cmd === 'mount_autostart_available') {
                return null;
            }
            if (cmd === 'mount_delete_config') {
                deleteAttempt += 1;
                if (deleteAttempt === 1) {
                    throw new Error('Mount is still stopping');
                }
                return undefined;
            }
            if (cmd === 'mount_uninstall_autostart') {
                return undefined;
            }
            return undefined;
        });

        await act(async () => {
            root.render(<MountManagerDialog onClose={() => {}} />);
        });
        await act(async () => {
            await Promise.resolve();
        });

        const deleteBtn = container.querySelector(
            'button[title="common.delete"]'
        ) as HTMLButtonElement | null;
        expect(deleteBtn).not.toBeNull();

        // First delete attempt fails -> autostart must NOT be uninstalled.
        calls.length = 0;
        await act(async () => {
            deleteBtn!.click();
        });
        await act(async () => {
            await Promise.resolve();
        });

        expect(calls).toEqual(['mount_delete_config']);
        expect(calls).not.toContain('mount_uninstall_autostart');
        expect(container.textContent).toContain('Mount is still stopping');

        // Retry succeeds -> delete runs first, then autostart is uninstalled.
        calls.length = 0;
        await act(async () => {
            deleteBtn!.click();
        });
        await act(async () => {
            await Promise.resolve();
        });

        const deleteIdx = calls.indexOf('mount_delete_config');
        const uninstallIdx = calls.indexOf('mount_uninstall_autostart');
        expect(deleteIdx).toBeGreaterThanOrEqual(0);
        expect(uninstallIdx).toBeGreaterThan(deleteIdx);
    });

    it('says that the login entry of a deleted mount was not removed', async () => {
        let deleted = false;
        mockedInvoke.mockImplementation(async (cmd: string) => {
            if (cmd === 'mount_list') return { storage_mode: 'sidecar', mounts: deleted ? [] : [SAMPLE_MOUNT] };
            if (cmd === 'mount_autostart_available') return null;
            if (cmd === 'mount_delete_config') deleted = true;
            if (cmd === 'mount_uninstall_autostart') throw new Error('Windows kept the task');
            return undefined;
        });
        await act(async () => {
            root.render(<MountManagerDialog onClose={() => {}} />);
        });
        await act(async () => {
            (container.querySelector('button[title="common.delete"]') as HTMLButtonElement).click();
        });
        await vi.waitFor(() => expect(container.querySelector('button[title="common.delete"]')).toBeNull());
        await act(async () => {
            await Promise.resolve();
        });
        expect(container.textContent).toContain('Windows kept the task');
    });

    it.each([
        ['made', false, true, 'mount_install_autostart', false],
        ['removed', true, false, 'mount_uninstall_autostart', true],
        ['changed', true, true, 'mount_install_autostart', true],
    ])('says that the login entry of a saved mount was not %s', async (_what, before, wanted, command, after) => {
        // jsdom has no layout: the list of the profiles scrolls when the form opens.
        Element.prototype.scrollTo ??= () => {};
        const calls: string[] = [];
        const mount = (auto_start: boolean) => ({ ...SAMPLE_MOUNT, config: { ...SAMPLE_MOUNT.config, auto_start } });
        let current = mount(before);
        mockedInvoke.mockImplementation(async (cmd: string, args?: unknown) => {
            calls.push(cmd);
            if (cmd === 'mount_list') return { storage_mode: 'sidecar', mounts: [current] };
            if (cmd === 'mount_autostart_blocked') return null;
            if (cmd === 'mount_save_config') {
                const { config } = args as { config: typeof SAMPLE_MOUNT.config };
                return (current = { ...current, config }).config;
            }
            if (cmd === command) throw new Error('Windows refused the task');
            return undefined;
        });
        await act(async () => {
            root.render(<MountManagerDialog onClose={() => {}} />);
        });
        const button = (name: string) =>
            [...container.querySelectorAll('button')].find(
                (b) => b.title === name || b.textContent?.trim() === name
            ) as HTMLButtonElement;
        await act(async () => {
            button('common.edit').click();
        });
        if (wanted !== before) {
            const label = [...container.querySelectorAll('label')].find((l) =>
                l.textContent?.includes('mountManager.fieldAutoStart')
            );
            await act(async () => {
                (label?.querySelector('input, button, [role="checkbox"]') as HTMLElement).click();
            });
        }
        await act(async () => {
            button('common.save').click();
        });
        await vi.waitFor(() => expect(calls[calls.length - 1], 'setup: the list is read again').toBe('mount_list'));
        await act(async () => {
            await Promise.resolve();
        });
        expect(calls, 'setup: the login entry was asked for').toContain(command);
        expect(container.textContent).toContain('Windows refused the task');
        expect(current.config.auto_start, 'the switch says what is there').toBe(after);
    });

    it('7AX0Qr: keeps retry unmount button visible after refresh when mount status is unmounting', async () => {
        let cleared = false;
        const calls: string[] = [];

        mockedInvoke.mockImplementation(async (cmd: string) => {
            calls.push(cmd);
            if (cmd === 'mount_list') {
                return {
                    storage_mode: 'sidecar',
                    mounts: [
                        {
                            config: SAMPLE_MOUNT.config,
                            status: cleared
                                ? SAMPLE_MOUNT.status
                                : {
                                      id: SAMPLE_MOUNT.config.id,
                                      state: 'unmounting' as const,
                                      pid: null,
                                      started_at: null,
                                      error: "Drive cleanup pending for 'Z:'; retry unmount",
                                  },
                        },
                    ],
                };
            }
            if (cmd === 'mount_autostart_available') {
                return null;
            }
            if (cmd === 'mount_stop') {
                cleared = true;
                return undefined;
            }
            return undefined;
        });

        await act(async () => {
            root.render(<MountManagerDialog onClose={() => {}} />);
        });
        await act(async () => {
            await Promise.resolve();
        });

        expect(container.textContent).toContain("Drive cleanup pending for 'Z:'; retry unmount");
        const retryStopBtn = container.querySelector(
            'button[title="mountManager.stop"]'
        ) as HTMLButtonElement | null;
        expect(retryStopBtn).not.toBeNull();
        expect(container.querySelector('button[title="mountManager.start"]')).toBeNull();

        await act(async () => {
            retryStopBtn!.click();
        });
        await act(async () => {
            await Promise.resolve();
        });

        expect(calls).toContain('mount_stop');
        expect(container.querySelector('button[title="mountManager.start"]')).not.toBeNull();
    });

    /** Opens the saved mount, moves it to `/tmp/moved` and saves. Answers what the login entry was asked. */
    async function moveSavedMount(autoStart: boolean, install: () => void = () => {}) {
        let config = { ...SAMPLE_MOUNT.config, auto_start: autoStart };
        const autostart: [string, unknown][] = [];
        mockedInvoke.mockImplementation(async (cmd: string, args?: unknown) => {
            if (cmd === 'mount_list') return { storage_mode: 'sidecar', mounts: [{ config, status: SAMPLE_MOUNT.status }] };
            if (cmd === 'mount_save_config') return (config = (args as { config: typeof config }).config);
            if (cmd === 'mount_install_autostart' || cmd === 'mount_uninstall_autostart') {
                autostart.push([cmd, args]);
                install();
            }
            return null;
        });
        Element.prototype.scrollTo = vi.fn(); // jsdom has none
        const click = (found: Element | null | undefined) => act(async () => (found as HTMLButtonElement).click());
        await act(async () => root.render(<MountManagerDialog onClose={() => {}} />));
        await click(container.querySelector('button[title="common.edit"]'));
        const input = [...container.querySelectorAll('input')].find((field) => field.value === '/tmp/office')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, '/tmp/moved');
            input.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await click([...container.querySelectorAll('button')].find((button) => button.textContent === 'common.save'));
        expect(config.mountpoint).toBe('/tmp/moved');
        return autostart;
    }

    it('writes the login entry again when a mount that has one is edited, and starts nothing now', async () => {
        expect(await moveSavedMount(true)).toEqual([['mount_install_autostart', { id: 'mnt-autostart-1', startNow: false }]]);
    });

    it('writes no login entry for an edited mount without autostart', async () => {
        expect(await moveSavedMount(false)).toEqual([]);
    });

    // A server of this account can have the name of the one the mount was saved
    // with by another account: the save says that it was picked here.
    it.each([false, true])('says whether the server was picked in the edit: %s', async (picked) => {
        vi.mocked(loadSavedServerProfiles).mockResolvedValueOnce([{ id: 'srv_b', name: 'office', host: 'h', port: 22, username: 'u', protocol: 'sftp' }] as never);
        const saves: unknown[] = [];
        mockedInvoke.mockImplementation(async (cmd: string, args?: unknown) => {
            if (cmd === 'mount_list') return { storage_mode: 'sidecar', mounts: [SAMPLE_MOUNT] };
            if (cmd === 'mount_suggest_path') return '/tmp/office';
            if (cmd === 'mount_save_config') { saves.push(args); return (args as { config: unknown }).config; }
            return null;
        });
        Element.prototype.scrollTo = vi.fn(); // jsdom has none
        const click = (found: Element | null | undefined) => act(async () => (found as HTMLButtonElement).click());
        await act(async () => root.render(<MountManagerDialog onClose={() => {}} />));
        const edit = () => click(container.querySelector('button[title="common.edit"]'));
        const button = (matches: (text: string) => boolean) => [...container.querySelectorAll('button')].find((b) => matches(b.textContent ?? ''));
        const save = () => click(button((text) => text === 'common.save'));
        await edit();
        if (picked) await click(button((text) => text.includes('office') && text.includes('sftp')));
        await save();
        // The next edit starts anew.
        await edit();
        await save();
        expect(saves).toEqual([
            { config: expect.objectContaining({ profile: 'office' }), serverChosen: picked },
            { config: expect.objectContaining({ profile: 'office' }), serverChosen: false },
        ]);
    });

    // CodeRabbit 5062737545 on #1805: the form kept a mount without an id, and
    // the next Save made a second one.
    it('saves the same mount again when neither the login entry nor the way back could be written', async () => {
        vi.mocked(loadSavedServerProfiles).mockResolvedValueOnce([{ id: 'srv_b', name: 'office', host: 'h', port: 22, username: 'u', protocol: 'sftp' }] as never);
        const saves: { id: string; auto_start: boolean }[] = [];
        let broken = true;
        mockedInvoke.mockImplementation(async (cmd: string, args?: unknown) => {
            if (cmd === 'mount_list') return { storage_mode: 'sidecar', mounts: saves.length ? [{ ...SAMPLE_MOUNT, config: { ...saves[0], id: 'mnt-new' } }] : [] };
            if (cmd === 'mount_suggest_path') return '/tmp/office';
            if (cmd === 'mount_install_autostart' && broken) throw new Error('systemctl failed');
            if (cmd === 'mount_save_config') {
                const { config } = args as { config: { id: string; auto_start: boolean } };
                saves.push(config);
                if (broken && saves.length === 2) throw new Error('disk full');
                return { ...config, id: config.id || 'mnt-new' };
            }
            return null;
        });
        Element.prototype.scrollTo = vi.fn(); // jsdom has none
        const click = (found: Element | null | undefined) => act(async () => (found as HTMLButtonElement).click());
        await act(async () => root.render(<MountManagerDialog onClose={() => {}} />));
        const button = (matches: (text: string) => boolean) => [...container.querySelectorAll('button')].find((b) => matches(b.textContent ?? ''));
        await click(button((text) => text === 'mountManager.addMount'));
        const autostart = [...container.querySelectorAll('[role="checkbox"]')].find((box) => box.parentElement?.textContent === 'mountManager.fieldAutoStart');
        await click(autostart);
        await click(button((text) => text === 'common.save'));
        expect(saves.map((config) => config.id)).toEqual(['', 'mnt-new']);
        expect(container.textContent).toContain('systemctl failed');
        broken = false;
        await click(button((text) => text === 'common.save'));
        expect(saves[2]).toMatchObject({ id: 'mnt-new', auto_start: true });
    });

    // CodeRabbit 5063476464 on #1805: the setting said off, the entry was still
    // there, and the next Save did not try to remove it.
    it('removes the login entry at the next save when neither it nor the way back could be written', async () => {
        vi.mocked(loadSavedServerProfiles).mockResolvedValueOnce([{ id: 'srv_b', name: 'office', host: 'h', port: 22, username: 'u', protocol: 'sftp' }] as never);
        let stored = { ...SAMPLE_MOUNT.config, id: 'mnt-odds', auto_start: true };
        let broken = true;
        let saves = 0;
        const removed: string[] = [];
        mockedInvoke.mockImplementation(async (cmd: string, args?: unknown) => {
            if (cmd === 'mount_list') return { storage_mode: 'sidecar', mounts: [{ ...SAMPLE_MOUNT, config: stored }] };
            if (cmd === 'mount_uninstall_autostart') {
                removed.push((args as { id: string }).id);
                if (broken) throw new Error('schtasks failed');
            }
            if (cmd === 'mount_save_config') {
                saves += 1;
                if (saves === 2) throw new Error('disk full');
                stored = (args as { config: typeof stored }).config;
                return stored;
            }
            return null;
        });
        Element.prototype.scrollTo = vi.fn(); // jsdom has none
        const click = (found: Element | null | undefined) => act(async () => (found as HTMLButtonElement).click());
        await act(async () => root.render(<MountManagerDialog onClose={() => {}} />));
        const button = (matches: (text: string) => boolean) => [...container.querySelectorAll('button')].find((b) => matches(b.textContent ?? '') || matches(b.title));
        await click(button((text) => text === 'common.edit'));
        const autostart = [...container.querySelectorAll('[role="checkbox"]')].find((box) => box.parentElement?.textContent === 'mountManager.fieldAutoStart');
        await click(autostart);
        await click(button((text) => text === 'common.save'));
        expect(stored.auto_start).toBe(false);
        expect(container.textContent).toContain('schtasks failed');
        broken = false;
        await click(button((text) => text === 'common.save'));
        expect(removed).toEqual(['mnt-odds', 'mnt-odds']);
        // Done: a save after it asks for nothing more.
        await click(button((text) => text === 'common.edit'));
        await click(button((text) => text === 'common.save'));
        expect(removed).toHaveLength(2);
    });

    it('shows why the login entry was not written', async () => {
        await moveSavedMount(true, () => { throw new Error('systemctl failed'); });
        expect(container.textContent).toContain('systemctl failed');
    });
});
