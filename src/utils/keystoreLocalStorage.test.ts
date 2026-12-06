// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// Tests for restoring the app preferences carried in a keystore backup: a
// preference that could not be restored must be reported to the caller, not
// swallowed, so the import message can say so.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const autostart = vi.hoisted(() => ({
    isEnabled: vi.fn(async () => true),
    enable: vi.fn(async () => {}),
    disable: vi.fn(async () => {}),
}));
const core = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/plugin-autostart', () => autostart);
vi.mock('@tauri-apps/api/core', () => core);

import { applyLocalStorage, collectLocalStorage } from './keystoreLocalStorage';

/** A `localStorage` that holds `capacity` keys and then throws, as a full quota does. */
const storageWithCapacity = (capacity: number) => {
    const items = new Map<string, string>();
    return {
        items,
        getItem: (key: string) => items.get(key) ?? null,
        setItem: (key: string, value: string) => {
            if (!items.has(key) && items.size >= capacity) {
                throw new DOMException('The quota has been exceeded.', 'QuotaExceededError');
            }
            items.set(key, value);
        },
        removeItem: (key: string) => { items.delete(key); },
    };
};

describe('applyLocalStorage', () => {
    beforeEach(() => {
        autostart.isEnabled.mockReset().mockResolvedValue(true);
        autostart.enable.mockReset().mockResolvedValue(undefined);
        autostart.disable.mockReset().mockResolvedValue(undefined);
        core.invoke.mockReset().mockResolvedValue({ is_portable: false });
    });

    /** Routes the mocked invoke by command name, like the real backend. */
    const mockBackend = (probe: unknown, storeCommands: Record<string, unknown> = {}) => {
        core.invoke.mockImplementation(async (cmd: string) => {
            if (cmd === 'portable_info') return probe;
            if (cmd in storeCommands) {
                const v = storeCommands[cmd];
                if (v instanceof Error) throw v;
                return v;
            }
            throw new Error(`unexpected command ${cmd}`);
        });
    };

    afterEach(() => {
        vi.unstubAllGlobals();
    });

    it('restores every whitelisted preference and reports no error', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);

        const result = await applyLocalStorage({ 'aeroftp-theme': 'dark', 'aeroftp-icon-theme': 'mono' });

        expect(result).toEqual({ applied: 2, error: null });
        expect(storage.items.get('aeroftp-theme')).toBe('dark');
    });

    it('reports a full quota instead of swallowing it', async () => {
        vi.stubGlobal('localStorage', storageWithCapacity(1));

        const result = await applyLocalStorage({
            'aeroftp-theme': 'dark',
            'aeroftp-custom-icons': 'x'.repeat(64),
            'aeroftp-icon-theme': 'mono',
        });

        expect(result).toEqual({ applied: 1, error: expect.stringContaining('QuotaExceededError') });
    });

    it('reports a launch-on-startup change that failed', async () => {
        vi.stubGlobal('localStorage', storageWithCapacity(10));
        autostart.enable.mockRejectedValue(new Error('autostart entry not writable'));

        const result = await applyLocalStorage({ _aeroftp_system_autostart: 'true', 'aeroftp-theme': 'dark' });

        expect(result).toEqual({ applied: 1, error: expect.stringContaining('autostart entry not writable') });
    });
    it('portable import restores preferences without changing installed autostart', async () => {
        vi.stubGlobal('localStorage', storageWithCapacity(10));
        core.invoke.mockResolvedValue({ is_portable: true });

        const result = await applyLocalStorage({ _aeroftp_system_autostart: 'true', 'aeroftp-theme': 'dark' });

        expect(result).toEqual({ applied: 1, error: null });
        expect(autostart.enable).not.toHaveBeenCalled();
        expect(autostart.disable).not.toHaveBeenCalled();
    });

    it('round-trips the scheduled appearance with its previous system preference', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);
        const schedule = JSON.stringify({ enabled: true, start: '19:00', end: '07:00', dayTheme: 'ice', nightTheme: 'green' });
        storage.setItem('aeroftp-theme', 'auto'); storage.setItem('aeroftp-theme-schedule', schedule);
        const exported = await collectLocalStorage(); storage.items.clear();
        await applyLocalStorage(exported);
        expect(storage.items.get('aeroftp-theme')).toBe('auto');
        expect(storage.items.get('aeroftp-theme-schedule')).toBe(schedule);
    });
    it('restores a legacy theme without retaining a newer schedule', async () => {
        const storage = storageWithCapacity(10); vi.stubGlobal('localStorage', storage);
        storage.setItem('aeroftp-theme-schedule', '{"enabled":true}');
        await applyLocalStorage({ 'aeroftp-theme': 'green' });
        expect(storage.items.has('aeroftp-theme-schedule')).toBe(false);
    });

    it('export on a Store build captures the StartupTask state, not the plugin', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);
        storage.setItem('aeroftp-theme', 'dark');
        mockBackend({ is_portable: false, install_format: 'msix' }, {
            store_startup_task_state: { taskId: 'AeroFTPStartup', state: 'enabled', canEnable: true },
        });

        const exported = await collectLocalStorage();

        expect(exported['_aeroftp_system_autostart']).toBe('true');
        expect(exported['aeroftp-theme']).toBe('dark');
        expect(autostart.isEnabled).not.toHaveBeenCalled();
    });

    it('restore on a Store build drives the StartupTask commands, not the plugin', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);
        mockBackend({ is_portable: false, install_format: 'msix' }, {
            store_startup_task_enable: { taskId: 'AeroFTPStartup', state: 'enabled', canEnable: true },
        });

        const result = await applyLocalStorage({ _aeroftp_system_autostart: 'true', 'aeroftp-theme': 'dark' });

        expect(result).toEqual({ applied: 2, error: null });
        expect(core.invoke).toHaveBeenCalledWith('store_startup_task_enable');
        expect(autostart.enable).not.toHaveBeenCalled();
        expect(autostart.disable).not.toHaveBeenCalled();
    });

    it('restore on a Store build reports a failed StartupTask command without touching the plugin', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);
        mockBackend({ is_portable: false, install_format: 'msix' }, {
            store_startup_task_enable: new Error('startup task command failed'),
        });

        const result = await applyLocalStorage({ _aeroftp_system_autostart: 'true', 'aeroftp-theme': 'dark' });

        expect(result).toEqual({ applied: 1, error: expect.stringContaining('startup task command failed') });
        expect(autostart.enable).not.toHaveBeenCalled();
        expect(storage.items.get('aeroftp-theme')).toBe('dark');
    });

    it('reports an OS-refused autostart restore instead of counting it as applied', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);
        mockBackend({ is_portable: false, install_format: 'msix' }, {
            // The OS refuses (user disabled the task): the command succeeds
            // but the state stays disabledByUser.
            store_startup_task_enable: { taskId: 'AeroFTPStartup', state: 'disabledByUser', canEnable: false },
        });

        const result = await applyLocalStorage({ _aeroftp_system_autostart: 'true', 'aeroftp-theme': 'dark' });

        expect(result.applied).toBe(1); // only the theme
        expect(result.error).toContain('refused by the OS');
        expect(autostart.enable).not.toHaveBeenCalled();
        expect(storage.items.get('aeroftp-theme')).toBe('dark');
    });

    it('keeps the classic plugin path for export and restore', async () => {
        const storage = storageWithCapacity(10);
        vi.stubGlobal('localStorage', storage);
        mockBackend({ is_portable: false, install_format: 'msi' });
        autostart.isEnabled.mockResolvedValue(false);

        const exported = await collectLocalStorage();
        expect(exported['_aeroftp_system_autostart']).toBe('false');
        expect(autostart.isEnabled).toHaveBeenCalledTimes(1);

        const result = await applyLocalStorage({ _aeroftp_system_autostart: 'true' });
        expect(result).toEqual({ applied: 1, error: null });
        expect(autostart.enable).toHaveBeenCalledTimes(1);
    });

});
