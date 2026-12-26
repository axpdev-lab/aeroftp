// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import { UPDATE_CLI_IN_USE, updateInstallFailure } from './updateInstallError';
import en from '../i18n/locales/en.json';
import pt from '../i18n/locales/pt.json';
import appSource from '../App.tsx?raw';
import rustSource from '../../src-tauri/src/update_cli_in_use.rs?raw';
import commandSource from '../../src-tauri/src/lib.rs?raw';

const t = (key: string) => (key === 'update.cliInUse' ? en.translations.update.cliInUse : key);

describe('a Windows update that did not start', () => {
    it.each(['msi', 'exe', 'portable'])('says that aeroftp-cli runs and keeps the %s download', (format) => {
        const failure = updateInstallFailure(UPDATE_CLI_IN_USE, format, t);
        expect(failure.message).toContain('aeroftp-cli is still running');
        expect(failure.keepsDownload).toBe(true);
    });

    it('shows any other error as it is, and drops only the portable download', () => {
        expect(updateInstallFailure('disk full', 'msi', t)).toEqual({ message: 'disk full', keepsDownload: true });
        expect(updateInstallFailure('disk full', 'portable', t)).toEqual({ message: 'disk full', keepsDownload: false });
    });

    it('has the drive disconnected before aeroftp-cli is ended', () => {
        const text = en.translations.update.cliInUse;
        expect(text).toContain('a drive is still mounted');
        expect(text.indexOf('disconnect the drive in File Explorer')).toBeGreaterThan(0);
        expect(text.indexOf('disconnect the drive in File Explorer')).toBeLessThan(text.indexOf('Task Manager'));
    });

    it('names Task Manager as both Portuguese versions of Windows do', () => {
        expect(pt.translations.update.cliInUse).toContain('Gerenciador de Tarefas (pt-BR)');
        expect(pt.translations.update.cliInUse).toContain('Gestor de Tarefas (pt-PT)');
    });

    // Any other answer before the ZIP is touched would drop a good download.
    it('gets that code, and stops no drive, before anything touches the download', () => {
        const start = commandSource.indexOf('async fn install_windows_update(');
        const helper = commandSource.indexOf('windows_update_helper::install_with_helper(', start);
        const before = commandSource.slice(start, helper);
        expect(before).toContain('update_cli_in_use::refuse_while_the_cli_is_in_use(');
        expect(before).toContain('mount_manager::has_mounted_drives()');
        expect(before).not.toContain('stop_all');
    });

    it('knows the code the backend answers', () => {
        expect(rustSource).toContain(`pub const UPDATE_CLI_IN_USE: &str = "${UPDATE_CLI_IN_USE}";`);
    });

    it('is what the update card shows', () => {
        const start = appSource.indexOf("await invoke('install_windows_update'");
        expect(start).toBeGreaterThan(0);
        const handler = appSource.slice(start, appSource.indexOf('}}', appSource.indexOf('catch (e)', start)));
        expect(handler).toContain('updateInstallFailure(e, updateAvailable.install_format, t)');
        expect(handler).toContain('error: failure.message');
        expect(handler).toContain('failure.keepsDownload ? {} : { completedPath: undefined }');
    });
});
