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
});
