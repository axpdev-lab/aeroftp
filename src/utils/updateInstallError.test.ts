// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import { UPDATE_CLI_IN_USE, updateInstallFailure } from './updateInstallError';
import en from '../i18n/locales/en.json';
import appSource from '../App.tsx?raw';
import rustSource from '../../src-tauri/src/update_cli_in_use.rs?raw';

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
