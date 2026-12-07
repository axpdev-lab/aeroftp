/**
 * The start folder a saved profile really opens: its `initialPath`, with the
 * hosted Nextcloud WebDAV root (`/remote.php/dav/files/<user>`) read as the
 * root. Profiles saved while the Felicloud, TAB.DIGITAL (and briefly Murena)
 * presets still carried a `basePath` kept that root both in the host URL and
 * in the start folder, and the provider joined them into a doubled URL.
 * Mirrors `strip_legacy_start_folder` in `src-tauri/src/profile_loader.rs`,
 * which the CLI and MCP use.
 *
 * `cryptBound` is true for a profile with an enabled crypt overlay: it keeps
 * its start folder as written, because the overlay scope is read from the
 * same `initialPath` unchanged (`profileOverlayScope`), and a start folder
 * rewritten below that scope sends paths outside it, as plaintext.
 *
 * Returns `null` for the root, so the WebDAV auto-detect drives as it does for
 * a freshly saved profile. Any other start folder is kept as written: a
 * Jianguoyun `/dav` is a folder of the account, not the server root.
 */

/** Hosted Nextcloud presets whose WebDAV root profiles saved as start folder. */
const NEXTCLOUD_ROOT_PRESETS: ReadonlySet<string> = new Set([
    'tabdigital',
    'tabdigital-webdav',
    'felicloud',
    'felicloud-webdav',
    'murena',
    'nextcloud',
]);

export const stripLegacyStartFolder = (
    initialPath: string | null | undefined,
    providerId: string | null | undefined,
    username: string | null | undefined,
    cryptBound: boolean,
): string | null => {
    if (!initialPath) return initialPath ?? null;
    if (cryptBound) return initialPath;
    const trimmed = initialPath.replace(/\/+$/, '');
    if (NEXTCLOUD_ROOT_PRESETS.has(providerId || '')) {
        // Blank is read trimmed; the path is compared with the username as stored.
        const user = username || '';
        if (user.trim() && trimmed === `/remote.php/dav/files/${user}`) return null;
    }
    return initialPath;
};

/**
 * The folder a used-storage scan of a saved profile starts at: the start
 * folder the connection opens, `/` when that is the root.
 */
export const profileScanRoot = (
    resolvedInitialPath: string,
    providerId: string | null | undefined,
    username: string | null | undefined,
    cryptBound: boolean,
): string => stripLegacyStartFolder(resolvedInitialPath, providerId, username, cryptBound) || '/';
