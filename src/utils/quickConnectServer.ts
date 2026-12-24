// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { ProviderType } from '../types';
import { connectionTargetKey } from './liveConnection';
import type { QueuedTarget } from './queuedTarget';

/** The server a quick connect transfer was queued for, as the journal keeps
 *  it: no secret, and no profile to find it again by. */
export interface QuickConnectServer {
    /** Shown to say which server to open. */
    label: string;
    /** The SHA-256 of {@link connectionTargetKey}. */
    target: string;
}

/** Where the user name says which account it is. Elsewhere it is in a token or
 *  an API key, which the journal must not hold: two accounts would look alike. */
const LOGIN_NAMES_THE_ACCOUNT: ReadonlySet<ProviderType> = new Set<ProviderType>([
    'ftp', 'ftps', 'sftp', 'scp', 'webdav', 's3', 'azure', 'swift',
]);

/** The server `queued` reaches, or `null` when a later connection could not be
 *  told apart from it: an account that is not in the login, or an overlay that
 *  was over it, without which a file would go out as it is. */
export async function quickConnectServer(queued: QueuedTarget): Promise<QuickConnectServer | null> {
    const { params } = queued;
    const protocol = params.protocol as ProviderType | undefined;
    if (!protocol || !LOGIN_NAMES_THE_ACCOUNT.has(protocol) || !params.server || !params.username) return null;
    if (queued.overlay !== null || queued.aeroVault !== null) return null;
    // A link opened from the system gets a new handle for its password each time.
    const { launchSecret: _handle, ...options } = params.options ?? {};
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(connectionTargetKey({ ...params, options })));
    const port = params.port && !params.server.endsWith(`:${params.port}`) ? `:${params.port}` : '';
    return {
        label: `${protocol}://${params.server.replace(/^[a-z][a-z0-9+.-]*:\/\//i, '').replace(/^[^/]*@/, '').replace(/[?#].*$/, '')}${port}`,
        target: Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join(''),
    };
}
