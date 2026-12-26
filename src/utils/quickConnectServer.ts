// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { isTelnyxS3Profile, telnyxProfileLabel, type ConnectionParams, type ProviderType } from '../types';
import { connectionTargetKey } from './liveConnection';
import type { QueuedTarget } from './queuedTarget';

/** The server a quick connect transfer was queued for, as the journal keeps
 *  it: no secret, and no profile to find it again by. */
export interface QuickConnectServer {
    /** Shown to say which server to open: protocol, host and port. A path can
     *  hold the token of a share. */
    label: string;
    /** The SHA-256 of the connection target, including the full URL path and query. */
    target: string;
}

/** Where the address and the user name say which storage it is. Elsewhere the
 *  account is in a token or an API key, which the journal must not hold: two
 *  accounts would look alike. Swift is not here: each connect opens the first
 *  container the account lists, so the same login can reach another one. */
const LOGIN_NAMES_THE_ACCOUNT: ReadonlySet<ProviderType> = new Set<ProviderType>([
    'ftp', 'ftps', 'sftp', 'scp', 'webdav', 's3', 'azure',
]);

/** The address of a server without the password it can carry, and its host. */
function withoutPassword(server: string): { address: string; host: string } {
    const [, scheme = '', authority, rest] = /^([a-z][a-z0-9+.-]*:\/\/)?([^/?#]*)(.*)$/is.exec(server)!;
    const at = authority.lastIndexOf('@');
    const host = authority.slice(at + 1);
    const login = authority.slice(0, Math.max(at, 0)).split(':')[0];
    return { address: `${scheme}${login && `${login}@`}${host}${rest}`, host };
}

/** Telnyx signs with an API key that can be in the password, beside a user name
 *  that then says nothing (`bridge_shared::telnyx_api_key`). The name tells the
 *  account when it is the key itself, or the label made from it. */
async function telnyxNamesTheAccount({ username, password }: ConnectionParams): Promise<boolean> {
    return username.trim().startsWith('KEY') || username.trim() === await telnyxProfileLabel(password ?? '');
}

/** The server `queued` reaches, or `null` when a later connection could not be
 *  told apart from it: an account that is not in the login, or an overlay that
 *  was over it, without which a file would go out as it is. */
export async function quickConnectServer(queued: QueuedTarget): Promise<QuickConnectServer | null> {
    const { params } = queued;
    const protocol = params.protocol as ProviderType | undefined;
    if (!protocol || !LOGIN_NAMES_THE_ACCOUNT.has(protocol) || !params.server || !params.username) return null;
    if (queued.overlay !== null || queued.aeroVault !== null) return null;
    if (isTelnyxS3Profile({ ...params, protocol, host: params.server }) && !await telnyxNamesTheAccount(params)) return null;
    const { address, host } = withoutPassword(params.server);
    // A link opened from the system gets a new handle for its password each time.
    const { launchSecret: _handle, ...options } = params.options ?? {};
    // connectionTargetKey strips a repeated :port from a bare host. Preserve
    // a URL verbatim: its path or query may itself end in those characters.
    const key = /[/?#]/.test(address)
        ? JSON.stringify([address, connectionTargetKey({ ...params, server: '', options })])
        : connectionTargetKey({ ...params, server: address, options });
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(key));
    const port = params.port && !host.endsWith(`:${params.port}`) ? `:${params.port}` : '';
    return {
        label: `${protocol}://${host}${port}`,
        target: Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join(''),
    };
}
