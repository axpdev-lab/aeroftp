// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** What `install_windows_update` answers when a process the app did not start
 *  runs `aeroftp-cli.exe` (`src-tauri/src/update_cli_in_use.rs`). */
export const UPDATE_CLI_IN_USE = 'UPDATE_CLI_IN_USE';

export interface UpdateInstallFailure {
    message: string;
    /** Whether the downloaded update can still be installed as it is. */
    keepsDownload: boolean;
}

/**
 * How a Windows update that did not start is shown.
 *
 * A portable update refused later discards its downloaded ZIP, so Install &
 * Restart would only find a missing file: the path is dropped, which leaves
 * Retry, and that downloads it again. The CLI check comes before any of it.
 */
export function updateInstallFailure(
    error: unknown,
    installFormat: string | undefined,
    t: (key: string) => string,
): UpdateInstallFailure {
    const text = String(error);
    if (text === UPDATE_CLI_IN_USE) {
        return { message: t('update.cliInUse'), keepsDownload: true };
    }
    return { message: text, keepsDownload: installFormat !== 'portable' };
}
