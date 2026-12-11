import type { ServerProfile } from '../types';
import { isConnectCancelledError } from './connectCancel';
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

/** The path of a server URL (`https://dav.jianguoyun.com/dav` gives `/dav`), '' when it has none. */
const serverUrlPath = (host: string | null | undefined): string => {
    const raw = (host || '').trim();
    const scheme = raw.indexOf('://');
    const afterScheme = scheme !== -1 && !/[/?#]/.test(raw.slice(0, scheme)) ? raw.slice(scheme + 3) : raw;
    const start = afterScheme.indexOf('/');
    const path = start === -1 ? '' : afterScheme.slice(start);
    const end = path.search(/[?#]/);
    return end === -1 ? path : path.slice(0, end);
};

/**
 * A Jianguoyun start folder `/dav` under a server URL that already ends in
 * `/dav`: the old preset carried `/dav/` both as the server path and as the
 * start folder, so such a profile asks for `/dav/dav/`, a folder the account
 * does not have. It is the root. A profile that keeps its written start
 * folder (`keepWritten`: an encrypted folder is bound, or the server said
 * the account has a real `dav` folder) keeps it as written, so it goes on
 * writing where it wrote before; `/dav/projects`, or `/dav` under a server
 * URL without that path, is a folder of its own. Mirrors
 * `is_legacy_jianguoyun_dav` in profile_loader.rs.
 */
const isLegacyJianguoyunDav = (
    path: string,
    providerId: string | null | undefined,
    host: string | null | undefined,
    keepWritten: boolean,
): boolean => !keepWritten
    && providerId === 'jianguoyun'
    && path.replace(/\/+$/, '') === '/dav'
    && serverUrlPath(host).replace(/\/+$/, '').endsWith('/dav');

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
 * A Jianguoyun `/dav` that the server URL already names is the root too,
 * unless the profile keeps its written start folder (`keepWritten`,
 * isLegacyJianguoyunDav); any other folder is kept as written. `host` is the
 * profile's server URL.
 */
export const startAndScope = (
    initialPath: string | null | undefined,
    remoteScope: string | null | undefined,
    providerId: string | null | undefined,
    username: string | null | undefined,
    host: string | null | undefined,
    keepWritten: boolean,
): StartAndScope => {
    const isRoot = (path: string) => isLegacyNextcloudRoot(path, providerId, username)
        || isLegacyJianguoyunDav(path, providerId, host, keepWritten);
    const startIsRoot = !!initialPath && isRoot(initialPath);
    const start = startIsRoot ? null : initialPath ?? null;
    const scope = remoteScope
        ? (isRoot(remoteScope) ? '/' : remoteScope)
        : (startIsRoot ? '/' : initialPath || '');
    return { start, scope };
};

/**
 * Whether a saved profile keeps its written start folder: an encrypted
 * folder is bound, or the server said the account has a real `dav` folder
 * (`jianguoyunDavFolder === 'present'`). Mirrors
 * `jianguoyun_dav_folder::keeps_written_start`.
 */
export const profileKeepsWrittenStart = (
    profile: Pick<ServerProfile, 'aeroCryptOverlay'> & Partial<Pick<ServerProfile, 'jianguoyunDavFolder'>>,
): boolean => !!profile.aeroCryptOverlay?.enabled || profile.jianguoyunDavFolder === 'present';

/**
 * The keep-written answer a connect uses for a saved profile: an enabled
 * binding always keeps the folder; a certain probe answer wins over the
 * stored `jianguoyunDavFolder` field, so a connect whose record failed still
 * opens where the server said; with no answer (`null`) the stored field
 * decides, as before.
 */
export const keepWrittenForConnect = (
    answer: boolean | null,
    profile: Pick<ServerProfile, 'aeroCryptOverlay'> & Partial<Pick<ServerProfile, 'jianguoyunDavFolder'>>,
): boolean => !!profile.aeroCryptOverlay?.enabled
    || (answer ?? profile.jianguoyunDavFolder === 'present');

export interface SavedKeepWrittenDeps {
    /**
     * The one-time Jianguoyun `dav` probe for the saved profile: resolves the
     * certain answer (`true`/`false`) or `null` when there is none. A rejected
     * promise that is not a connect cancellation also reads as `null`.
     */
    settle: (savedServerId: string) => Promise<boolean | null>;
    /** The saved profile list, or a rejection when it cannot be read. */
    loadProfiles: () => Promise<readonly ServerProfile[]>;
    /**
     * The endpoint this connect opens ([`connectEndpoint`]). The answer
     * stored in the profile is read only when the profile names this same
     * endpoint: a Quick Connect form edited to another server path or port
     * gets no stored answer about another endpoint, as the probe gives it
     * none (`SettleEndpoint` in Rust).
     */
    endpoint: ConnectEndpoint;
    /** How long to wait for `settle` before reading it as unknown
     *  (default [`SETTLE_WAIT_LIMIT_MS`]). */
    settleWaitMs?: number;
}

/**
 * The longest a saved connect waits for the `dav` settle command, a backstop
 * twice the backend's own limit (`user_partitions::SETTLE_WAIT`, 15 s): only
 * a command that never answers reaches it.
 */
export const SETTLE_WAIT_LIMIT_MS = 30_000;

/**
 * The endpoint a Jianguoyun `dav` answer is about: server URL, the port the
 * connection uses and user name. Mirrors `jianguoyun_dav_folder::endpoint_of`
 * in Rust, and is what the GUI sends the settle command as
 * `expectedEndpoint`. A URL with a scheme names its own port and the port
 * field is ignored (null); a URL without one is joined to the field, a
 * missing or zero field being the default 443 (`endpoint_port`).
 */
export interface ConnectEndpoint {
    host: string | null;
    port: number | null;
    username: string | null;
}

/** The [`ConnectEndpoint`] of a connect's parameters or of a saved profile. */
export const connectEndpoint = (
    source: { server?: string | null; host?: string | null; port?: number | null; username?: string | null },
): ConnectEndpoint => {
    const host = source.server ?? source.host ?? null;
    return {
        host,
        port: host === null || host.includes('://') ? null : (source.port || 443),
        username: source.username ?? null,
    };
};

const sameEndpoint = (a: ConnectEndpoint, b: ConnectEndpoint): boolean =>
    a.host === b.host && a.port === b.port && a.username === b.username;

/**
 * The keep-written answer for a saved-profile connect: the server is asked
 * once first (its certain answer is recorded and also returned, so it is used
 * even when the record failed), then the profile list is read and
 * [`keepWrittenForConnect`] combines the fresh answer with the stored one. A
 * list that cannot be read keeps the folder as the profile wrote it, whatever
 * the answer: a binding enabled after the probe read its profile cannot be
 * ruled out without the list. A profile no longer in the list follows a
 * certain answer (it came from a profile the probe rule matched) and keeps
 * nothing without one. A cancelled settle propagates: the connect must not go
 * on.
 */
export const resolveSavedKeepWritten = async (
    savedServerId: string | undefined,
    deps: SavedKeepWrittenDeps,
): Promise<boolean> => {
    if (!savedServerId) return false;
    // The backend ends its own wait well before this limit (`SETTLE_WAIT`);
    // past it the command never answered (a stranded IPC call), so the
    // answer is unknown and the connect goes on instead of hanging.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const limit = new Promise<null>((resolve) => {
        timer = setTimeout(() => resolve(null), deps.settleWaitMs ?? SETTLE_WAIT_LIMIT_MS);
    });
    const answer = await Promise.race([deps.settle(savedServerId), limit])
        .catch((error: unknown) => {
            if (isConnectCancelledError(error)) throw error;
            return null;
        })
        .finally(() => clearTimeout(timer));
    const profiles = await deps.loadProfiles().catch(() => null);
    const profile = profiles?.find((p) => p.id === savedServerId);
    if (profile) {
        const stored = sameEndpoint(connectEndpoint(profile), deps.endpoint);
        return keepWrittenForConnect(answer, stored ? profile : { aeroCryptOverlay: profile.aeroCryptOverlay });
    }
    // Unreadable list: the folder as written, as an enabled binding cannot
    // be ruled out. A profile gone from a readable list: the certain answer.
    if (!profiles) return true;
    return answer ?? false;
};

/**
 * [`startAndScope`] of a saved profile: its `initialPath` and its binding's
 * `remoteScope`, each with the `{username}` template filled with the user
 * name as stored (left as written when the name cannot fill it).
 */
export const profileStartAndScope = (
    profile: Pick<ServerProfile, 'aeroCryptOverlay' | 'initialPath' | 'username' | 'providerId'> & Partial<Pick<ServerProfile, 'host' | 'jianguoyunDavFolder'>>,
): StartAndScope => {
    // As `resolveUsernameTemplate` fills it (imported from there, this
    // module would import cryptScope.ts, which imports this one).
    const filled = (path: string | null | undefined) => (path ? expandUsernameInPath(path, profile.username) : path);
    return startAndScope(
        filled(profile.initialPath),
        filled(profile.aeroCryptOverlay?.remoteScope),
        profile.providerId,
        profile.username,
        profile.host,
        profileKeepsWrittenStart(profile),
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
    host: string | null | undefined,
    keepWritten: boolean,
): string => startAndScope(resolvedInitialPath, null, providerId, username, host, keepWritten).start || '/';
