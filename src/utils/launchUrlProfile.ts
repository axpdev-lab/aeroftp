// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { connectionProtocol } from '../providers/connectionManifest';
import { resolveProfileS3Location, s3RegionFromPresetHost } from '../providers/registry';
import { resolveUsernameTemplate } from './cryptScope';
import { isLocalOrFilenHost } from './legacyStartFolder';
import { dosyaWorkspace } from './storageDedup';
import { joinRemotePath } from './transferQueueJournal';
import { hasUnresolvedUsernameTemplate, USERNAME_TEMPLATE_UNRESOLVED } from './usernameTemplate';
import type { ConnectionParams, OpenRequest, RemoteFile, ServerProfile } from '../types';

/** A bare `host:port` from the connect form. A URL, a path, and an
 *  unbracketed IPv6 address stay whole: their colons are not a port. */
export function splitInlineHostPort(
  server: string | undefined,
): { host: string; port: number } | null {
  if (!server || server.includes('://') || server.includes('/')) return null;
  const portOf = (possiblePort: string): number | null => {
    if (!/^[0-9]+$/.test(possiblePort)) return null;
    const parsed = Number(possiblePort);
    if (parsed < 1 || parsed > 65535 || String(parsed) !== possiblePort) return null;
    return parsed;
  };
  if (server.startsWith('[')) {
    const end = server.indexOf(']');
    if (end <= 1 || server.charAt(end + 1) !== ':') return null;
    if (server.indexOf(':', end + 2) !== -1) return null;
    const port = portOf(server.slice(end + 2));
    if (port === null) return null;
    return { host: server.slice(0, end + 1), port };
  }
  const colon = server.indexOf(':');
  if (colon <= 0 || colon !== server.lastIndexOf(':')) return null;
  const port = portOf(server.slice(colon + 1));
  if (port === null) return null;
  return { host: server.slice(0, colon), port };
}

/** A server string safe for a debug log: no user, query, or fragment. */
export function redactServerForLog(server: string | undefined): string | undefined {
  if (!server) return server;
  if (server.includes('://')) {
    try {
      const parsed = new URL(server);
      return `${parsed.protocol}//${parsed.host}${parsed.pathname}`;
    } catch {
      return '<redacted-url>';
    }
  }
  const withoutUser = server.includes('@') ? server.slice(server.lastIndexOf('@') + 1) : server;
  const query = withoutUser.indexOf('?');
  const hash = withoutUser.indexOf('#');
  let end = withoutUser.length;
  if (query >= 0) end = Math.min(end, query);
  if (hash >= 0) end = Math.min(end, hash);
  return withoutUser.slice(0, end);
}

export type SignInProfileMatch =
  | { kind: 'found'; profile: ServerProfile }
  | { kind: 'missing' }
  | { kind: 'ambiguous' };

/** The saved profile a sign-in link (`dropbox://<profile name>/Photos/`)
 *  opens. The link's host names the profile, or else its account, in any
 *  case; a link with none opens the provider's only saved profile. More than
 *  one profile at the deciding step is `ambiguous`: guessing could open the
 *  wrong account. */
export const matchSignInProfile = (
  profiles: ServerProfile[],
  protocol: string,
  hint: string | undefined,
): SignInProfileMatch => {
  const candidates = profiles.filter(s => (s.protocol || 'ftp') === protocol);
  const wanted = (hint || '').trim().toLowerCase();
  if (!wanted) {
    if (candidates.length === 1) return { kind: 'found', profile: candidates[0] };
    return candidates.length > 1 ? { kind: 'ambiguous' } : { kind: 'missing' };
  }
  const byName = candidates.filter(s => s.name.toLowerCase() === wanted);
  const matches = byName.length > 0
    ? byName
    : candidates.filter(s => (s.username || '').toLowerCase() === wanted);
  if (matches.length > 1) return { kind: 'ambiguous' };
  return matches.length === 1 ? { kind: 'found', profile: matches[0] } : { kind: 'missing' };
};

const launchDefaultPort = (protocol: string) => connectionProtocol(protocol)?.defaultPort || 21;

/** An S3 `?endpoint=` as compared: scheme and host in any case, no trailing
 *  slash. The path keeps its case: `/TenantA` and `/tenanta` are two
 *  endpoints to the S3 backend. */
export const normalizedEndpoint = (endpoint: string | undefined) => {
  const value = (endpoint || '').trim().replace(/\/+$/, '');
  const parts = value.match(/^([a-z][a-z0-9+.-]*:\/\/)?([^/?#]*)(.*)$/i);
  return parts ? `${(parts[1] || '').toLowerCase()}${parts[2].toLowerCase()}${parts[3]}` : value;
};

/** The user name a connection stores when the link names none: GitHub
 *  connects as `token` (App.tsx), Dosya as `api-key` (the API key is the
 *  password), every other protocol keeps it empty. */
export const effectiveUsername = (protocol: string, username: string | undefined) =>
  username || (protocol === 'github' ? 'token' : protocol === 'dosya' ? 'api-key' : '');

/** The transport options a launch URL pins (`webdavScheme` from an
 *  `https://` or `http://` WebDAV link, `tlsMode` from `ftpes://`): an open
 *  session is reused only when it runs the same one, so a plain session never
 *  stands in for a link that asked for TLS. */
const TRANSPORT_OPTIONS = ['webdavScheme', 'tlsMode'] as const;

/** The bucket a profile or a session opens. A Dosya workspace sits there in a
 *  launch, but under another option in a profile the CLI saved. */
const ownBucket = (protocol: string, options: ServerProfile['options']): string =>
  (protocol === 'dosya' ? dosyaWorkspace(options) : options?.bucket) || '';

/** The endpoint a launch URL names: protocol, host (any case), port (the
 *  manifest default when absent), user, bucket, the S3 endpoint override and
 *  the repository branch. */
const launchEndpoint = (req: OpenRequest) => {
  const protocol = req.protocol || 'sftp';
  return {
    protocol,
    host: (req.server || '').toLowerCase(),
    port: req.port || launchDefaultPort(protocol),
    username: effectiveUsername(protocol, req.username),
    bucket: req.options?.bucket || '',
    endpoint: normalizedEndpoint(req.options?.endpoint),
    branch: req.options?.githubBranch || '',
  };
};

/** The region an AWS regional S3 host spells, read next to the AWS suffix
 *  as the backend reads it (`aws_region_from_host` in launch_url.rs):
 *  `s3.<region>`, `s3-<region>`, `s3.dualstack.<region>`, also behind a
 *  virtual-hosted bucket, on `.amazonaws.com` and `.amazonaws.com.cn`. A
 *  bucket label that looks like an endpoint does not count; the global host
 *  spells none. */
const awsRegionalHostRegion = (host: string): string | undefined => {
  const value = host.toLowerCase();
  const stem = value.endsWith('.amazonaws.com.cn')
    ? value.slice(0, -'.amazonaws.com.cn'.length)
    : value.endsWith('.amazonaws.com') ? value.slice(0, -'.amazonaws.com'.length) : undefined;
  if (!stem) return undefined;
  const labels = stem.split('.').reverse();
  const last = labels[0];
  let region: string | undefined;
  if (last.startsWith('s3-')) region = last.slice(3);
  else if (labels[1] === 's3') region = last;
  else if (labels[1] === 'dualstack' && labels[2] === 's3') region = last;
  if (!region) return undefined;
  const parts = region.split('-');
  const valid = parts.length >= 3
    && parts.every(part => /^[a-z0-9]+$/.test(part))
    && /^[0-9]+$/.test(parts[parts.length - 1]);
  return valid ? region : undefined;
};

/** The signing region an AWS S3 host implies, lowercased: any regional
 *  spelling `awsRegionalHostRegion` reads (a virtual-hosted bucket host
 *  included), and `us-east-1` for the global `s3.amazonaws.com`. A region,
 *  not an endpoint: two hosts with the same region here can still be two
 *  different endpoints (two buckets), so `hostsMatch` never uses it. */
const awsRegionFromHost = (host: string): string | undefined => {
  if (host === 's3.amazonaws.com') return 'us-east-1';
  return awsRegionalHostRegion(host);
};

/** The region of an AWS S3 service endpoint host, lowercased: the global
 *  `s3.amazonaws.com` names `us-east-1`, `s3.<region>.amazonaws.com` (and its
 *  `.com.cn` spelling) names its region, any other host names none. Only the
 *  service endpoint itself, never a host with a bucket label or another
 *  endpoint family (`s3-<region>`, dualstack) in front: `hostsMatch` reads two
 *  hosts as one endpoint through this, and `alpha.s3.eu-west-1.amazonaws.com`
 *  and `beta.s3.eu-west-1.amazonaws.com` are two buckets, not one. */
const awsServiceEndpointRegion = (host: string): string | undefined => {
  if (host === 's3.amazonaws.com') return 'us-east-1';
  const regional = /^s3\.([a-z0-9-]+)\.amazonaws\.com(\.cn)?$/.exec(host);
  return regional ? regional[1] : undefined;
};

/** The AWS host a region is matched by: the global endpoint for `us-east-1`,
 *  else the regional one. China regions also answer on the `.com.cn` spelling;
 *  that spelling is kept here only so `hostsMatch` reads both host spellings
 *  of one region as the same endpoint (the backend itself builds
 *  `s3.<region>.amazonaws.com`). */
const awsHostForRegion = (region: string): string => {
  if (region === 'us-east-1') return 's3.amazonaws.com';
  return region.startsWith('cn-') ? `s3.${region}.amazonaws.com.cn` : `s3.${region}.amazonaws.com`;
};

/** Whether two hosts name the same endpoint: equal, or both AWS S3 service
 *  endpoint hosts of the same region (`s3.amazonaws.com` and
 *  `s3.us-east-1.amazonaws.com` are both us-east-1, so either spelling
 *  matches the other). Two virtual-hosted bucket hosts of one region are two
 *  endpoints: the region alone never makes hosts equal. */
const hostsMatch = (a: string, b: string): boolean => {
  if (a === b) return true;
  const region = awsServiceEndpointRegion(a);
  return region !== undefined && region === awsServiceEndpointRegion(b);
};

/** The host of an endpoint option and, separately, the port it spells (when
 *  it spells one) and the port its scheme dials when it does not. The backend
 *  (`normalize_s3_endpoint`) adds the connection's configured port to an
 *  endpoint that names none, and otherwise leaves the scheme's own default,
 *  so the comparison has to keep the two apart. */
const endpointHostPort = (
  endpoint: string | undefined,
): { host: string; port?: number; schemeDefaultPort?: number } | null => {
  const value = (endpoint || '').trim();
  if (!value) return null;
  try {
    const url = new URL(/^[a-z][a-z0-9+.-]*:\/\//i.test(value) ? value : `https://${value}`);
    if (!url.hostname) return null;
    const port = url.port ? Number(url.port) : undefined;
    const schemeDefaultPort = url.protocol === 'http:' ? 80 : url.protocol === 'https:' ? 443 : undefined;
    return { host: url.hostname.toLowerCase(), port, schemeDefaultPort };
  } catch {
    return null;
  }
};

/** The host and port an S3 side matches a launch URL by. A side whose `host`
 *  field is empty (the `amazon-s3` preset stores none, only a region and a
 *  bucket) or is the global AWS host resolves through its explicit endpoint's
 *  host, else the regional AWS host its region names (`s3.<region>.amazonaws.com`,
 *  the host the backend builds when no endpoint is set; the `.com.cn` spelling
 *  of a China region reads as the same region), so a launch URL's regional
 *  host matches the profile and its secret is loaded (#1534). */
const sideHostPort = (
  protocol: string,
  side: { host?: string; port?: number; options?: { endpoint?: string; region?: string } },
): { host: string; port: number } => {
  const fallbackPort = side.port || launchDefaultPort(protocol);
  const host = (side.host || '').toLowerCase();
  if (protocol !== 's3' || (host && host !== 's3.amazonaws.com')) return { host, port: fallbackPort };
  const explicit = endpointHostPort(side.options?.endpoint);
  if (explicit) {
    // The port the backend dials for this endpoint: the one it spells, else
    // the connection's configured port (`normalize_s3_endpoint` adds it),
    // else the scheme's own default. Never the S3 protocol default alone:
    // a `port: 9000` profile with a portless endpoint reaches 9000, not 443.
    const port = explicit.port ?? side.port ?? explicit.schemeDefaultPort ?? fallbackPort;
    return { host: explicit.host, port };
  }
  const regionOption = (side.options?.region || '').trim().toLowerCase();
  const region = regionOption || awsServiceEndpointRegion(host) || 'us-east-1';
  return { host: awsHostForRegion(region), port: fallbackPort };
};

/** The region an S3 host itself spells, lowercased: an AWS regional host
 *  (`s3.eu-west-1.amazonaws.com`), or a host built from the `{region}`
 *  template of the preset the shared table assigns it
 *  (`s3.eu-central-2.wasabisys.com`). A global host (`s3.amazonaws.com`,
 *  `s3.wasabisys.com`) or a custom endpoint spells none. */
export const s3HostSpelledRegion = (host: string | undefined): string | undefined => {
  const value = (host || '').trim().toLowerCase();
  if (!value) return undefined;
  return awsRegionalHostRegion(value) ?? s3RegionFromPresetHost(value)?.toLowerCase();
};

/** Whether a stored S3 side (a saved profile, an open session) is
 *  self-contradictory: an AWS regional host with another `region` option.
 *  The connection signs with that option there (an AWS host is not an
 *  explicit endpoint), so the side names two regions at once. A preset host
 *  that spells its region (`s3.eu-central-2.wasabisys.com`) is an explicit
 *  endpoint whose region wins over a stale stored one (an importer's
 *  `us-east-1`, #1506), so it is not a conflict on a stored side. The global
 *  host names no region of its own, so it never conflicts. A side with an
 *  explicit endpoint never connects to its host field (the resolver takes
 *  the endpoint first), and that endpoint's region wins the same way, so
 *  its inactive host is not read at all. */
const sideRegionConflict = (host: string, regionOption: string | undefined, endpoint?: unknown): boolean => {
  if (typeof endpoint === 'string' && endpoint.trim()) return false;
  const explicit = (regionOption || '').trim().toLowerCase();
  if (!explicit) return false;
  const regional = awsRegionalHostRegion(host);
  return regional !== undefined && regional !== explicit;
};

/** The host an S3 launch link connects to: its explicit endpoint's host when
 *  it names an endpoint (the connection and the backend's region inference,
 *  `s3_endpoint_region`, both take the endpoint over the server field), else
 *  the server host. An endpoint that does not parse names no host. */
const launchActiveS3Host = (req: OpenRequest): string => {
  const endpoint = req.options?.endpoint;
  if (typeof endpoint === 'string' && endpoint.trim()) return endpointHostPort(endpoint)?.host ?? '';
  return (req.server || '').toLowerCase();
};

/** The region an S3 launch link's active host (its explicit endpoint's, else
 *  its server's: `launchActiveS3Host`) spells and the explicit `region` it
 *  states, when the two disagree (`s3.eu-west-1.amazonaws.com` or
 *  `s3.eu-central-2.wasabisys.com` with a `?region=` naming another one);
 *  null when they agree, either is absent, or the link is not S3. Unlike a
 *  stored side, a link that contradicts itself is untrusted input: it never
 *  reuses a saved profile or an open tab, and the confirmation flags it. */
export const launchS3RegionConflict = (req: OpenRequest): { hostRegion: string; region: string } | null => {
  if ((req.protocol || '').toLowerCase() !== 's3') return null;
  const region = typeof req.options?.region === 'string' ? req.options.region.trim() : '';
  const hostRegion = s3HostSpelledRegion(launchActiveS3Host(req));
  if (!region || hostRegion === undefined || hostRegion === region.toLowerCase()) return null;
  return { hostRegion, region };
};

/** A launch link's options as the connect takes them: a blank endpoint
 *  (`?endpoint=`) names none, so a matched profile's endpoint applies. The
 *  matcher, the dialog, the region and the connect all read it so
 *  (`openRemoteUrlSession` drops it before the profile merge). */
export const launchLinkOptions = (req: Pick<OpenRequest, 'options'>): OpenRequest['options'] => {
  const options = req.options;
  if (!options || typeof options.endpoint !== 'string' || options.endpoint.trim()) return options;
  const rest = { ...options };
  delete rest.endpoint;
  return rest;
};

/** Endpoint and signing region the connect of an S3 launch link uses, from
 *  the shared resolver (`resolveProfileS3Location`) over the same inputs
 *  `openRemoteUrlSession` hands `connectToFtp`: the link's server, its options
 *  over the matched profile's, and the profile's preset over the link's. */
export const launchS3Location = (
  req: OpenRequest,
  profile?: Pick<ServerProfile, 'providerId' | 'options'> | null,
) => resolveProfileS3Location(
  profile ? (profile.providerId ?? req.providerId) : req.providerId,
  profile ? { ...profile.options, ...launchLinkOptions(req) } : launchLinkOptions(req),
  req.server,
);

type S3LocationSide = {
  host?: string;
  providerId?: string;
  options?: { endpoint?: unknown; region?: unknown; accountId?: unknown; jurisdiction?: unknown };
};

/** Whether two S3 save targets have the same effective signing region. */
export const s3EffectiveRegionsMatch = (
  protocol: string,
  left: S3LocationSide,
  right: S3LocationSide,
): boolean => {
  if (protocol !== 's3') return true;
  const regionOption = (side: S3LocationSide) =>
    typeof side.options?.region === 'string' ? side.options.region : undefined;
  if (sideRegionConflict((left.host || '').toLowerCase(), regionOption(left), left.options?.endpoint)
    || sideRegionConflict((right.host || '').toLowerCase(), regionOption(right), right.options?.endpoint)) return false;
  const effectiveRegion = (side: S3LocationSide) => {
    const host = (side.host || '').toLowerCase();
    const hostRegion = awsRegionFromHost(host);
    const hasEndpoint = typeof side.options?.endpoint === 'string' && side.options.endpoint.trim().length > 0;
    if (!hasEndpoint && hostRegion) {
      return (regionOption(side) || '').trim() || hostRegion;
    }
    return resolveProfileS3Location(side.providerId, side.options, side.host).signingRegion;
  };
  return effectiveRegion(left) === effectiveRegion(right);
};

/** The endpoint a matched profile supplies to a launch whose link names
 *  none: the connection takes the profile's options under the link's, so
 *  that endpoint is where it goes. Null when the link names one or the
 *  profile has none. */
export const launchProfileEndpoint = (req: Pick<OpenRequest, 'options'>, profile?: Pick<ServerProfile, 'options'> | null): string | null => {
    if (launchLinkOptions(req)?.endpoint) return null;
    const endpoint = profile?.options?.endpoint;
    return typeof endpoint === 'string' && endpoint.trim() ? endpoint : null;
};

/** The signing region an open S3 session connected with, from the shared
 *  resolver over the parameters it connected with. */
const sessionS3SigningRegion = (params: ConnectionParams): string =>
  resolveProfileS3Location(params.providerId, params.options, params.server).signingRegion;

/** Whether an open session already is the one a launch URL names, so a
 *  second launch switches to it instead of opening a duplicate tab. Another
 *  bucket, S3 endpoint or branch on the same server is another session.
 *  `effectiveBranch` is the branch the connection will actually use (the
 *  saved profile's when the link names none), overriding the link's own.
 *  For S3 the session must sign with the region the launch connects with:
 *  `launchSigningRegion`, the one the caller resolved over the matched
 *  profile and showed for confirmation (`launchS3Location`), else the link's
 *  own. A custom host names no region, so the host alone cannot tell a
 *  session in another region apart: reusing it would open another region
 *  than the one confirmed. */
export const openSessionMatchesLaunch = (
  params: ConnectionParams,
  req: OpenRequest,
  effectiveBranch?: string,
  launchSigningRegion?: string,
): boolean => {
  const target = launchEndpoint(req);
  if (effectiveBranch !== undefined) target.branch = effectiveBranch;
  const protocol = params.protocol || 'ftp';
  const side = sideHostPort(protocol, { host: params.server, port: params.port, options: params.options });
  const targetSide = sideHostPort(target.protocol, { host: req.server, port: req.port, options: req.options });
  return protocol === target.protocol
    && hostsMatch(side.host, targetSide.host)
    && side.port === targetSide.port
    && !sideRegionConflict((params.server || '').toLowerCase(), params.options?.region, params.options?.endpoint)
    && !launchS3RegionConflict(req)
    && (protocol !== 's3' || sessionS3SigningRegion(params) === (launchSigningRegion ?? launchS3Location(req).signingRegion))
    && ownBucket(protocol, params.options) === target.bucket
    && normalizedEndpoint(params.options?.endpoint) === target.endpoint
    && (params.options?.githubBranch || '') === target.branch
    && TRANSPORT_OPTIONS.every(key => !req.options?.[key] || params.options?.[key] === req.options[key])
    && effectiveUsername(protocol, params.username) === target.username;
};

const firstOptionString = (
  options: ServerProfile['options'] | undefined,
  keys: readonly string[],
): string | undefined => {
  if (!options) return undefined;
  const record = options as Record<string, unknown>;
  for (const key of keys) {
    const value = record[key];
    if (typeof value === 'string' && value.trim()) return value.trim().toLowerCase();
  }
  return undefined;
};

/** Whether a saved WebDAV profile connects over HTTPS. Explicit settings win;
 *  `auto`/absent follows the backend: HTTPS on 443, HTTP on 80, and HTTP on
 *  nonstandard ports only for local or Filen hosts. */
const profileUsesHttpsWebdav = (profile: ServerProfile, effectivePort: number): boolean => {
  const host = (profile.host || '').trim();
  if (/^http:\/\//i.test(host)) return false;
  if (/^https:\/\//i.test(host)) return true;
  const scheme = firstOptionString(profile.options, ['webdavScheme', 'tls_mode', 'tlsMode', 'ftpsMode']);
  if (scheme === 'http') return false;
  if (scheme === 'https') return true;
  if (effectivePort === 443) return true;
  if (effectivePort === 80) return false;
  return !isLocalOrFilenHost(host);
};

/** Whether a launch URL would downgrade a saved profile's transport security
 *  (for example an `http://` WebDAV link or a `tlsMode=none` FTP link matched
 *  against an HTTPS/TLS profile, which would otherwise send the saved password
 *  in cleartext). */
export const launchDowngradesProfileTransport = (
  profile: ServerProfile,
  req: OpenRequest,
  protocol: string,
  effectivePort: number,
): boolean => {
  if (protocol === 'webdav') {
    const reqScheme = (req.options?.webdavScheme || '').trim().toLowerCase();
    if (reqScheme === 'http' && profileUsesHttpsWebdav(profile, effectivePort)) {
      return true;
    }
  }
  if (protocol === 'ftp') {
    const reqTls = (req.options?.tlsMode || '').trim().toLowerCase();
    // An FTP profile with no stored mode connects with explicit TLS.
    const savedTls = firstOptionString(profile.options, ['tlsMode', 'ftpsMode', 'tls_mode']) ?? 'explicit';
    if (reqTls === 'none' && (savedTls === 'explicit' || savedTls === 'implicit')) {
      return true;
    }
  }
  return false;
};

/** Whether a launch folder addresses the saved profile's start folder. An
 *  absent link folder imposes no constraint. A named folder requires a saved
 *  start folder: an absent one means the login folder, not explicit root.
 *  Trailing slashes are equivalent and case stays significant. Raw equality
 *  keeps literal URL saves idempotent; otherwise only the saved path expands
 *  its `{username}` template, leaving the URL path literal. */
export const launchFolderMatchesProfile = (profile: ServerProfile, req: OpenRequest): boolean => {
  if (!req.initialPath) return true;
  if (!profile.initialPath) return false;
  const normalize = (path: string | null | undefined) => (path || '/').replace(/\/+$/, '') || '/';
  const target = normalize(req.initialPath);
  return normalize(profile.initialPath) === target
    || normalize(resolveUsernameTemplate(profile.initialPath, profile.username)) === target;
};

/** Whether a saved profile supplies the secret for a launch URL that carries
 *  none. A URL without a bucket or an S3 endpoint takes the profile's; the
 *  branch does not change the secret, and the URL's branch is the one used.
 *  A link that downgrades the saved profile's transport to cleartext never
 *  matches, so its secret is never sent over plain HTTP or plain FTP. */
export const savedProfileMatchesLaunch = (profile: ServerProfile, req: OpenRequest): boolean => {
  const target = launchEndpoint(req);
  const protocol = profile.protocol || 'ftp';
  const side = sideHostPort(protocol, profile);
  const targetSide = sideHostPort(target.protocol, { host: req.server, port: req.port, options: req.options });
  return protocol === target.protocol
    && hostsMatch(side.host, targetSide.host)
    && side.port === targetSide.port
    && !sideRegionConflict((profile.host || '').toLowerCase(), profile.options?.region, profile.options?.endpoint)
    && !launchS3RegionConflict(req)
    && !launchDowngradesProfileTransport(profile, req, protocol, side.port)
    && effectiveUsername(target.protocol, profile.username) === target.username
    && (!target.bucket || ownBucket(protocol, profile.options) === target.bucket)
    && (!target.endpoint || normalizedEndpoint(profile.options?.endpoint) === target.endpoint);
};

/** The folder a launch opens once its tab is up, the open one or a fresh
 *  connect: the link's own path, `/` included (a `dropbox://work/` link asks
 *  for the root, so a tab left in a subfolder moves there). `null` when the
 *  link names no folder (`sftp://host`, `dropbox://work`): the open tab stays
 *  where it is, and a fresh connect keeps the profile's start folder. A
 *  `{username}` in it is filled with the link's user name, as a fresh
 *  connect fills its start folder (`connectStartFolder`): the confirmation
 *  shows that folder, and an open tab and a fresh connect both open it. */
export const launchFolderToOpen = (initialPath: string | undefined, username?: string | null): string | null =>
  resolveUsernameTemplate(initialPath, username);

/** The start folder a launch's connect opens: the folder the launch already
 *  filled (`launchFolderToOpen`, `launchStartFolder`) and showed, as it is,
 *  never filled twice. One that still holds `{username}` (a user name that
 *  cannot fill it, or one that writes it back: `/{{username}name}` filled
 *  with `user` reads `/{username}`) is refused as every connect refuses it,
 *  since the backend fills a start folder again and would open another
 *  folder than the one shown. */
export const launchConnectFolder = (folder: string | null | undefined): string | null => {
  if (!folder) return null;
  if (hasUnresolvedUsernameTemplate(folder)) throw new Error(USERNAME_TEMPLATE_UNRESOLVED);
  return folder;
};

/** The last segment of a link path that ends without a slash
 *  (`sftp://h/usr/local/etc`). The parser cannot tell a folder from a file
 *  there, so the launch opens the parent (`/usr/local`) and, once it is
 *  listed, enters the entry when it is a folder or selects it when it is a
 *  file (#1534). `null` when the link names a folder (`/usr/local/etc/`), the
 *  root, or no path. */
export const launchEntryToOpen = (req: Pick<OpenRequest, 'initialPath' | 'name' | 'isDir'>): string | null =>
  req.initialPath && !req.isDir && req.name ? req.name : null;

/** The path a link names, as the confirmation shows it: its folder, plus the
 *  entry the launch enters or selects there. */
export const launchPathShown = (folder: string, entry: string | null): string =>
  entry ? joinRemotePath(folder, entry) : folder;

const withoutTrailingSlash = (path: string): string =>
  path.length > 1 ? path.replace(/\/+$/, '') || '/' : path;

/** The last segment of a link waiting for its folder's listing: armed once
 *  the launch landed on that folder, in its own tab and connect phase.
 *  `landing` is the path the tab reported there (a WebDAV root such as
 *  `/remote.php/dav/files/u/` for a link's `/`), not the link's spelling. */
export interface LaunchEntryWait {
  entry: string;
  phase: number;
  sessionId: string;
  landing: string;
}

/** The tab as it stands at each step of a waiting entry. `busy` holds while
 *  its listing is not usable yet: a listing in flight, an overlay unlock
 *  pending, or its decrypted reload. */
export interface LaunchEntryView {
  phase: number;
  activeSessionId: string | null;
  connected: boolean;
  busy: boolean;
  path: string;
  files: ReadonlyArray<RemoteFile>;
}

export type LaunchEntryStep =
  | { kind: 'wait' }
  | { kind: 'drop' }
  | { kind: 'enter' | 'select'; file: RemoteFile };

/** Two remote folders are the same one with or without a trailing slash. */
export const sameLaunchFolder = (a: string, b: string): boolean => withoutTrailingSlash(a) === withoutTrailingSlash(b);

/** Opens a launch's own folder on a session already signed in. When that
 *  listing fails, the session's ordinary folder (`ordinary`, the profile's
 *  start or the login folder) is opened once instead, on the same session:
 *  no new sign-in, no code asked again. A cancelled listing (`keepError`),
 *  a connect no longer current (a lock, a newer connect, `stillCurrent`),
 *  no ordinary folder, or one that is the launch's own folder end the
 *  fallback with the first error, and so does a fallback that fails too. A connect that stops being current while
 *  the fallback lists returns null: nothing of it may be shown. */
export const listLaunchFolder = async <T>(
  folder: string,
  ordinary: () => Promise<string | null>,
  list: (path: string) => Promise<T>,
  stillCurrent: () => boolean,
  keepError: (error: unknown) => boolean,
): Promise<{ listed: T; fellBack: boolean } | null> => {
  try {
    return { listed: await list(folder), fellBack: false };
  } catch (error) {
    if (keepError(error) || !stillCurrent()) throw error;
    const other = await ordinary().catch(() => null);
    if (!other || !stillCurrent() || sameLaunchFolder(other, folder)) throw error;
    let listed: T;
    try {
      listed = await list(other);
    } catch (second) {
      // A failed fallback reports the launch folder's error, the one the
      // user asked about; a cancel of the fallback stays a cancel.
      throw keepError(second) ? second : error;
    }
    return stillCurrent() ? { listed, fellBack: true } : null;
  }
};

/** The landing a connect reports for the folder it was asked to open
 *  (`asked`, absolute or null) once the tab shows `shown`: the tab's folder
 *  when it is that folder, as the link spells it or as the live connection
 *  spells it (`spelled`, from `provider_place_path`: a WebDAV files root
 *  lists `/remote.php/dav/files/u/docs` for `/docs`). Anything else is no
 *  landing, even after a listing of the asked folder: a provider that lists a
 *  path without entering it reports another folder (its `pwd`), and the last
 *  segment joined to that one would open the wrong path. A folder that only
 *  ends like the asked one (`/Projects/docs` for `/docs`) is another folder.
 *  With no folder asked, the tab's folder is the landing. */
export const launchLandingOf = (asked: string | null | undefined, shown: string, spelled?: string | null): string | null => {
  if (!asked) return shown;
  return sameLaunchFolder(shown, asked) || (!!spelled && sameLaunchFolder(shown, spelled)) ? shown : null;
};

/** What a waiting entry does now: it is dropped once its tab, its phase, its
 *  connection or its folder is gone (a folder left while the listing was
 *  busy included, so a return to it does not revive the entry), waits while
 *  the listing is not usable, then is entered (a folder) or selected (a
 *  file), and dropped when the entry is not listed. */
export const launchEntryStep = (wait: LaunchEntryWait, view: LaunchEntryView): LaunchEntryStep => {
  if (view.phase !== wait.phase || view.activeSessionId !== wait.sessionId || !view.connected) return { kind: 'drop' };
  if (!sameLaunchFolder(view.path, wait.landing)) return { kind: 'drop' };
  if (view.busy) return { kind: 'wait' };
  const file = view.files.find(f => f.name === wait.entry);
  if (!file) return { kind: 'drop' };
  return { kind: file.is_dir ? 'enter' : 'select', file };
};

/** The folder a fresh connect from a link opens on: the link's own path,
 *  else the start folder of the saved profile it matched, else the root. */
export const launchStartFolder = (
  initialPath: string | undefined,
  profile?: Pick<ServerProfile, 'initialPath' | 'username'>,
): string => initialPath || resolveUsernameTemplate(profile?.initialPath, profile?.username) || '/';
