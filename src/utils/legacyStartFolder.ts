import type { ServerProfile } from '../types';
import { expandUsernameInPath } from './usernameTemplate';

/** Hosted Nextcloud presets whose WebDAV root profiles saved as start folder. */
const NEXTCLOUD_ROOT_PRESETS: ReadonlySet<string> = new Set([
    'tabdigital',
    'tabdigital-webdav',
    'felicloud',
    'felicloud-webdav',
    'murena',
    'nextcloud',
]);

/**
 * Whether `path` repeats the Nextcloud WebDAV root of a hosted Nextcloud
 * preset (`/remote.php/dav/files/<user>`), which is the root: profiles saved
 * while the Felicloud, TAB.DIGITAL (and briefly Murena) presets still carried
 * a `basePath` kept it both in the host URL and in the start folder, and the
 * provider joined them into a doubled URL.
 */
const isLegacyNextcloudRoot = (
    path: string,
    providerId: string | null | undefined,
    username: string | null | undefined,
): boolean => {
    if (!NEXTCLOUD_ROOT_PRESETS.has(providerId || '')) return false;
    // Blank is read trimmed; the path is compared with the username as stored.
    const user = username || '';
    return !!user.trim() && path.replace(/\/+$/, '') === `/remote.php/dav/files/${user}`;
};

/** Where a saved profile opens and where its crypt overlay is bound. */
export interface StartAndScope {
    /**
     * The folder the connection opens. `null` when the start folder is a
     * legacy root read as the root, so the WebDAV auto-detect drives as it
     * does for a freshly saved profile; an unset start folder comes back as
     * it came.
     */
    start: string | null;
    /** The folder the crypt overlay is bound to: '' when the profile names neither. */
    scope: string;
}

/**
 * The start folder of a profile and the folder its crypt overlay is bound to,
 * from one rule, so the two never name one folder in two spellings. Both
 * folders come with `{username}` already filled. The hosted Nextcloud WebDAV
 * root is read as the root whichever field names it: the profile form pins
 * the overlay folder to the start folder when it saves (#369), so the same
 * root also arrives as `remoteScope`. The scope is `remoteScope` when the
 * binding names one, else the start folder.
 *
 * Mirrors `start_and_scope` in `src-tauri/src/profile_loader.rs`, which the
 * CLI, MCP and AeroCloud use; both run `src/shared/start-and-scope-cases.json`.
 * Any other folder is kept as written: a Jianguoyun `/dav` is a folder of the
 * account, not the server root.
 */
export const startAndScope = (
    initialPath: string | null | undefined,
    remoteScope: string | null | undefined,
    providerId: string | null | undefined,
    username: string | null | undefined,
): StartAndScope => {
    const startIsRoot = !!initialPath && isLegacyNextcloudRoot(initialPath, providerId, username);
    const start = startIsRoot ? null : initialPath ?? null;
    const scope = remoteScope
        ? (isLegacyNextcloudRoot(remoteScope, providerId, username) ? '/' : remoteScope)
        : (startIsRoot ? '/' : initialPath || '');
    return { start, scope };
};

/**
 * [`startAndScope`] of a saved profile: its `initialPath` and its binding's
 * `remoteScope`, each with the `{username}` template filled with the user
 * name as stored (left as written when the name cannot fill it).
 */
export const profileStartAndScope = (
    profile: Pick<ServerProfile, 'aeroCryptOverlay' | 'initialPath' | 'username' | 'providerId'>,
): StartAndScope => {
    // As `resolveUsernameTemplate` fills it (imported from there, this
    // module would import cryptScope.ts, which imports this one).
    const filled = (path: string | null | undefined) => (path ? expandUsernameInPath(path, profile.username) : path);
    return startAndScope(
        filled(profile.initialPath),
        filled(profile.aeroCryptOverlay?.remoteScope),
        profile.providerId,
        profile.username,
    );
};

/**
 * The folder a used-storage scan of a saved profile starts at: the start
 * folder the connection opens, `/` when that is the root.
 */
export const profileScanRoot = (
    resolvedInitialPath: string,
    providerId: string | null | undefined,
    username: string | null | undefined,
): string => startAndScope(resolvedInitialPath, null, providerId, username).start || '/';
