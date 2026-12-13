// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { connectionProtocol } from '../providers/connectionManifest';
import { resolveProfileS3Location } from '../providers/registry';
import { isFourSharedProvider, isOAuthProvider, type ConnectionParams, type ProviderType } from '../types';
import { destinationKey, sameDestination, webdavUserNameRefused } from './legacyStartFolder';
import { connectTlsMode, loadedOptionOn, webdavConnectBasePath } from './profileSecurity';

/** The arguments of `provider_probe_alive` for the tab whose connection is
 *  `params`: the account it expects in the backend's single provider slot.
 *  Protocol and user alone matched another server with the same user, so the
 *  probe also gets the saved profile, the endpoint, and an S3 tab's bucket,
 *  endpoint and region, and finds the slot not alive unless it holds that
 *  profile on that endpoint (or, without one, that host and port). An unset port is sent unset: the backend
 *  resolves the default the connection used. An S3 tab sends the endpoint
 *  and signing region its connect sent (`resolveProfileS3Location`: a preset
 *  can leave them implicit in the options), a WebDAV tab the scheme override
 *  its connect sent (`connectTlsMode`), so the backend rebuilds the target
 *  with the connect's own rule (review R10 on #1712). */
export const probeAliveArgs = (params: ConnectionParams | undefined, protocol?: string | null) => {
    const resolvedProtocol = protocol ?? params?.protocol ?? null;
    const s3 = resolvedProtocol === 's3' && params
        ? resolveProfileS3Location(params.providerId, params.options, params.server)
        : null;
    return {
        protocol: resolvedProtocol,
        username: params?.username || null,
        profileId: params?.savedServerId || null,
        host: params?.server || null,
        port: params?.port || null,
        bucket: params?.options?.bucket || null,
        endpoint: s3 ? s3.endpoint : params?.options?.endpoint || null,
        region: s3 ? s3.signingRegion : params?.options?.region || null,
        basePath: webdavConnectBasePath(resolvedProtocol ?? undefined, params?.options),
        ...(resolvedProtocol === 'webdav' && {
            anonymous: loadedOptionOn(params?.options, 'anonymous'),
            tlsMode: connectTlsMode('webdav', params?.options) ?? null,
            // The preset decides the port a written 0 or an unset one opens
            // (Filen Desktop 1900), so the backend rebuilds the tab's target
            // with it.
            providerId: params?.providerId || null,
        }),
    };
};

/** The port a connection without a saved profile reaches: its own, else the
 *  protocol's default. */
const effectivePort = (params: ConnectionParams, protocol: string) =>
    params.port || connectionProtocol(protocol)?.defaultPort || null;

/** Whether an open tab without a saved profile, `tab`, is the target a
 *  connect asks for, `wanted`: same user, server, effective port, S3
 *  bucket, endpoint and region, and WebDAV base path (the connect places the
 *  URL under it, `webdavConnectBasePath`), and for WebDAV and S3 the
 *  destination the connect resolves (`sameResolvedTarget`).
 *  Only then may the connect reuse that tab's live session (#128-C). */
export const sameQuickConnectTarget = (tab: ConnectionParams, wanted: ConnectionParams, protocol: string): boolean =>
    (tab.username || '') === (wanted.username || '')
    && (tab.server || '') === (wanted.server || '')
    && effectivePort(tab, protocol) === effectivePort(wanted, protocol)
    && (tab.options?.bucket || '') === (wanted.options?.bucket || '')
    && (tab.options?.endpoint || '') === (wanted.options?.endpoint || '')
    && (tab.options?.region || '') === (wanted.options?.region || '')
    && sameWebdavCollection(tab, wanted, protocol)
    && sameResolvedTarget(tab, wanted, protocol);

/** Protocols whose fields alone do not name where the connect lands: a
 *  WebDAV scheme follows the `webdavScheme` option and the host, an S3
 *  endpoint and signing region follow the preset. */
const RESOLVED_TARGET_PROTOCOLS: ReadonlySet<string> = new Set(['webdav', 's3']);

/** Whether `tab` and `wanted` resolve to one destination under the explicit
 *  `protocol` ([`destinationKey`]: the WebDAV URL with its scheme, the S3
 *  endpoint and signing region): the same host, port and fields over http
 *  and https are two transports (review R10 on #1712). A WebDAV URL whose
 *  `{username}` either side's user name cannot fill opens nothing, so it is
 *  no target, not even its twin's ([`webdavUserNameRefused`]). */
const sameResolvedTarget = (tab: ConnectionParams, wanted: ConnectionParams, protocol: string): boolean => {
    const kind = protocol.trim().toLowerCase();
    if (!RESOLVED_TARGET_PROTOCOLS.has(kind)) return true;
    const [a, b] = [{ ...tab, protocol: kind }, { ...wanted, protocol: kind }];
    if (kind === 'webdav' && (webdavUserNameRefused(a) || webdavUserNameRefused(b))) return false;
    return destinationKey(a) === destinationKey(b);
};

/** A WebDAV collection can expose different trees to anonymous and signed-in sessions. */
const sameWebdavCollection = (tab: ConnectionParams, wanted: ConnectionParams, protocol: string): boolean =>
    protocol !== 'webdav' || (
        loadedOptionOn(tab.options, 'anonymous') === loadedOptionOn(wanted.options, 'anonymous')
        && webdavConnectBasePath(protocol, tab.options) === webdavConnectBasePath(protocol, wanted.options)
    );

/** Protocols whose login is a credential the server checks as sent: an FTP,
 *  SFTP or SCP user, an S3 access key, a WebDAV Basic or Digest user. `Alice`
 *  and `alice` are two logins there. */
const CREDENTIAL_LOGIN_PROTOCOLS: ReadonlySet<string> = new Set(['ftp', 'ftps', 'sftp', 'scp', 's3', 'webdav']);

/** Whether `tab` and `wanted` sign in as one login. On a credential protocol
 *  the login as sent, case included (no login on both sides is one login).
 *  An OAuth or 4shared connection carries a display name, not a login, and is
 *  not compared; any other provider compares the login when both name one. */
export const sameLogin = (tab: ConnectionParams, wanted: ConnectionParams, protocol: string): boolean => {
    const kind = protocol.trim().toLowerCase();
    const [a, b] = [tab.username || '', wanted.username || ''];
    if (CREDENTIAL_LOGIN_PROTOCOLS.has(kind)) return a === b;
    if (isOAuthProvider(kind as ProviderType) || isFourSharedProvider(kind as ProviderType)) return true;
    return !a || !b || a === b;
};

/** Whether a connect for `wanted` may reactivate the open tab whose
 *  connection is `tab` instead of connecting again (#128-C). Two tabs of
 *  one saved profile are the same account, but a request can carry a saved
 *  profile's id for another destination or login (a Quick Connect the
 *  profile lookup matched, a profile edited since the tab opened: another
 *  WebDAV collection, port, bucket, user or access key), so the login
 *  (`sameLogin`) and the destination the connect lands on are compared as
 *  well (`sameDestination`, the rule the profile lookup uses); without saved
 *  profiles the whole target is. The probe that follows checks the old tab
 *  against the slot, so it cannot vouch for the request (review R10 on
 *  #1712). */
export const reusesOpenTab = (tab: ConnectionParams, wanted: ConnectionParams, protocol: string): boolean => {
    if (tab.protocol !== protocol) return false;
    return (tab.savedServerId && wanted.savedServerId)
        ? tab.savedServerId === wanted.savedServerId && sameLogin(tab, wanted, protocol) && sameDestination(tab, wanted)
        : sameQuickConnectTarget(tab, wanted, protocol);
};
