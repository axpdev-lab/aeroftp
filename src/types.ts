// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { canonicalPresetId } from './providers/connectionManifest';
import { maskCredential } from './utils/maskCredential';

/**
 * What the server said about its quota the last time it was asked, cached on
 * the profile. `unsupported` is an answer: this server has no quota to give.
 * A failed request is not an answer and never writes this.
 */
export interface QuotaAnswer {
  state: "reported" | "unsupported";
  checked_at: string;
}

// Remote file from FTP server
export interface RemoteFile {
  name: string;
  path: string;
  size: number | null;
  is_dir: boolean;
  modified: string | null;
  permissions: string | null;
  metadata?: Record<string, string>;
}

export interface FileListResponse {
  files: RemoteFile[];
  current_path: string;
  /** Display-only names keyed by canonical paths, supplied by an unlocked overlay. */
  breadcrumb_labels?: Record<string, string>;
}

// Supported storage provider types
export type ProviderType =
  | "ftp"
  | "ftps"
  | "sftp"
  /** SCP over SSH, for servers that have no SFTP subsystem. */
  | "scp"
  | "webdav"
  | "s3"
  | "aerocloud"
  | "googledrive"
  | "googlephotos"
  | "dropbox"
  | "onedrive"
  | "mega"
  | "proton"
  | "box"
  | "pcloud"
  | "azure"
  | "filen"
  | "fourshared"
  | "zohoworkdrive"
  | "internxt"
  | "kdrive"
  | "jottacloud"
  | "drime"
  | "filelu"
  | "koofr"
  | "opendrive"
  | "yandexdisk"
  | "github"
  | "gitlab"
  | "swift"
  | "immich"
  | "twake"
  | "imagekit"
  | "uploadcare"
  | "backblaze"
  | "cloudinary"
  | "dosya"
  | "peer"
  /**
   * Portable device over MTP/WPD. Session from PLACES discovery, or a saved
   * device profile matched by fingerprint (not host+password path).
   * See APPENDIX-DEVICE-PROFILES.
   */
  | "mtp";

// Check if a provider type requires OAuth2 authentication
export const isOAuthProvider = (type: ProviderType): boolean => {
  return (
    type === "googledrive" ||
    type === "googlephotos" ||
    type === "dropbox" ||
    type === "onedrive" ||
    type === "box" ||
    type === "pcloud" ||
    type === "zohoworkdrive" ||
    type === "yandexdisk"
  );
};

// Check if a provider type requires OAuth 1.0 authentication (4shared)
export const isFourSharedProvider = (type: ProviderType): boolean => {
  return type === "fourshared";
};

// Check if a provider type is AeroCloud
export const isAeroCloudProvider = (type: ProviderType): boolean => {
  return type === "aerocloud";
};

// SFTP and SCP: one SSH connection, signed in the same way (password or key,
// the same known_hosts), so the host-key prompt, the key file and the SSH
// badges apply to both. What SFTP adds on top (resume, ranges, delta sync,
// parallel transfers) stays keyed on "sftp" alone.
export const isSshProtocol = (protocol?: string | null): boolean =>
  protocol === "sftp" || protocol === "scp";

// Protocol class label shown on My Servers tiles (OAuth / API / WebDAV / E2E / FTP / SFTP / SCP / S3 / Swift / Azure / MTP)
// "Crypt" is a profile-level class (not a transport): a saved profile with an
// enabled crypt overlay reads as "Crypt" regardless of its backend. See
// getProfileProtocolClass.
export type ProtocolClass = "OAuth" | "API" | "WebDAV" | "E2E" | "FTP" | "FTPS" | "SFTP" | "SCP" | "S3" | "Swift" | "Azure" | "AeroCloud" | "Crypt" | "MTP";

export const getProtocolClass = (type: ProviderType): ProtocolClass => {
  if (isOAuthProvider(type) || isFourSharedProvider(type)) return "OAuth";
  if (isAeroCloudProvider(type)) return "AeroCloud";
  // Proton Drive encrypts on this machine in both modes (AeroFTP's native
  // client and the official CLI), as MEGA does in both of its modes: the
  // mode is the second badge (`getProtonConnectionBadge`), not the class.
  if (type === "filen" || type === "internxt" || type === "mega" || type === "proton") return "E2E";
  if (type === "webdav") return "WebDAV";
  if (type === "ftps") return "FTPS";
  if (type === "ftp") return "FTP";
  if (type === "sftp") return "SFTP";
  if (type === "scp") return "SCP";
  if (type === "s3") return "S3";
  // OpenStack Swift is its own object-storage class, not a generic native
  // API: Quick Connect badges already label it "Swift", so the My Servers
  // badge and the sidebar filters agree with it.
  if (type === "swift") return "Swift";
  if (type === "azure") return "Azure";
  // Portable USB MTP/WPD (not an HTTP "API" cloud).
  if (type === "mtp") return "MTP";
  // Native API providers (Koofr, Jottacloud, OpenDrive, kDrive, Drime, FileLu, Yandex, GitHub, GitLab, Immich)
  return "API";
};

// Encryption strength (bits) for the E2E class. MEGA uses AES-128 for files;
// Filen and Internxt use AES-256 zero-knowledge encryption; Proton Drive file
// content is OpenPGP with AES-256 session keys.
export const getE2EBits = (type: ProviderType): 128 | 256 | null => {
  if (type === "mega") return 128;
  if (type === "filen" || type === "internxt" || type === "proton") return 256;
  return null;
};

// Protocols that are a provider of their own: a saved profile without a
// `providerId` takes the protocol as its provider id (legacy back-fill in
// My Servers and the saved-servers list).
export const NATIVE_PROVIDER_PROTOCOLS: ReadonlySet<string> = new Set([
  "mega", "proton", "box", "pcloud", "azure", "filen", "internxt", "kdrive", "drime",
  "filelu", "koofr", "opendrive", "yandexdisk", "googledrive", "dropbox", "onedrive",
  "fourshared", "zohoworkdrive", "github", "gitlab", "immich", "twake", "dosya",
]);

// Check if a provider uses non-FTP backend (provider_* Tauri commands)
export const isNonFtpProvider = (type: ProviderType): boolean => {
  return [
    "googledrive",
    "dropbox",
    "onedrive",
    "s3",
    "webdav",
    "mega",
    "proton",
    "sftp",
    "scp",
    "box",
    "pcloud",
    "azure",
    "filen",
    "fourshared",
    "zohoworkdrive",
    "internxt",
    "kdrive",
    "jottacloud",
    "drime",
    "filelu",
    "koofr",
    "opendrive",
    "yandexdisk",
    "github",
    "gitlab",
    "swift",
    "immich",
    "twake",
    "imagekit",
    "uploadcare",
    "backblaze",
    "cloudinary",
    "dosya",
    // AeroShare peer drives browse a local replica through the provider_*
    // command surface (protocol "peer"), so they dispatch like any non-FTP
    // provider. The replica is read-only in Phase 1.
    "peer",
    // Portable MTP/WPD sessions installed into ProviderState from PLACES.
    "mtp",
  ].includes(type);
};

// True for every protocol the GUI drives through the `provider_*` command
// surface. FTP and FTPS are included: since v3.1.5 they connect as
// providers too, so a check like `!usesProviderApi(protocol)` is false for
// every connected session (issue #591 found a parallel batch branch that had
// been unreachable behind exactly that check).
export const usesProviderApi = (protocol?: ProviderType): boolean =>
  !!protocol && (protocol === 'ftp' || protocol === 'ftps' || isNonFtpProvider(protocol));

// Check if a provider is a traditional FTP/FTPS connection (uses ftp_* Tauri commands)
export const isFtpProtocol = (type: ProviderType): boolean => {
  return type === "ftp" || type === "ftps";
};

// Backends where a transparent encryption overlay (AeroCrypt / rclone-crypt)
// does NOT apply and must NOT be offered. These accept only specific content
// or impose their own path/object model, so writing encrypted blobs through
// them is confusing at best and corrupts/rejects uploads at worst:
//  - Media-only APIs (images/video, transformations, flat or media-library
//    layout): Immich, ImageKit, Uploadcare, Cloudinary, Google Photos.
//  - Code / release hosting (repos, not arbitrary file storage): GitHub, GitLab.
// Google Photos is already excluded by isNonFtpProvider (OAuth media), but is
// listed for clarity. Everything else that uses a provider backend supports
// arbitrary file CRUD, so the overlay applies.
const CRYPT_OVERLAY_INCOMPATIBLE: ReadonlySet<string> = new Set([
  "immich",
  "imagekit",
  "uploadcare",
  "cloudinary",
  "googlephotos",
  "github",
  "gitlab",
  // MTP is whole-file object transfer with weak metadata; crypt overlay
  // would invent a filesystem model the device does not have.
  "mtp",
]);

// True when a transparent crypt overlay can be offered for this protocol.
// Used by both the runtime context-menu entries and the connection-form
// overlay toggle so the two surfaces stay consistent (provider-aware: the
// overlay only shows where it is actually usable).
export const providerSupportsCryptOverlay = (
  type?: ProviderType | string | null,
): boolean => {
  if (!type) return false;
  if (type === "ftp" || type === "ftps") return true;
  return (
    isNonFtpProvider(type as ProviderType) &&
    !CRYPT_OVERLAY_INCOMPATIBLE.has(type)
  );
};

// First-class native-API provider protocols. A saved profile with one of
// these protocols is authoritative: the connect path must NOT override it
// from a registry preset. Some providers expose BOTH a native API protocol
// and a WebDAV registry preset sharing the same providerId (Koofr,
// OpenDrive); the registry-preset override used to flip a native profile to
// 'webdav' and connect it over WebDAV, which 404s against the bare API host
// (issue #213). Generic protocols (ftp/ftps/sftp/s3/webdav) are deliberately
// excluded: those legitimately rely on the registry preset for dispatch.
const NATIVE_API_PROTOCOLS: ReadonlySet<string> = new Set([
  "mega", "proton", "box", "pcloud", "azure", "filen", "internxt", "kdrive", "drime",
  "filelu", "koofr", "opendrive", "yandexdisk", "googledrive", "dropbox",
  "onedrive", "fourshared", "zohoworkdrive", "github", "gitlab", "immich",
  "jottacloud", "swift", "twake", "dosya",
]);

export const isNativeApiProtocol = (protocol?: string | null): boolean => {
  return !!protocol && NATIVE_API_PROTOCOLS.has(protocol);
};

const NATIVE_API_WITHOUT_QUOTA: ReadonlySet<string> = new Set(["azure", "immich", "github", "gitlab"]);

/** The host an address reaches. A path or a query can name any other one. */
const hostOf = (address?: string | null): string => {
  const written = (address ?? "").trim();
  try {
    return new URL(written.includes("://") ? written : `https://${written}`).hostname.toLowerCase();
  } catch {
    return "";
  }
};

// True when the backend reports its own real storage quota, so the
// manual total-storage override and the recursive used-storage scan are
// pointless noise and must be hidden in the connection form.
//
//  - Native-API providers report quota from their account API, except the
//    ones in NATIVE_API_WITHOUT_QUOTA: nothing to read there, so the manual
//    cap is the only total they can have.
//  - Swift is a protocol, not a service: only Blomp is known to send its
//    quota. Any other server may leave it out, so it keeps the cap.
//  - Koofr and OpenDrive are special even over WebDAV: their DAV servers
//    return 0 for the RFC 4331 quota properties, so the backend fetches
//    the real quota from the provider REST API instead (webdav.rs
//    storage_info special-cases app.koofr.net and webdav.opendrive.com).
//    So a Koofr/OpenDrive profile, API or WebDAV, never needs the cap.
//  - Yandex Disk over WebDAV (webdav.yandex.ru) returns real RFC 4331
//    quota via the standard PROPFIND path, so the cap and used-scan are
//    pointless noise there too (#270 comment 17195110).
//
// Raw FTP/FTPS/SFTP, generic S3/WebDAV, and USED-but-no-TOTAL backends
// (Backblaze B2) are deliberately NOT covered: they keep the override.
export const providerServesQuota = (
  protocol?: string | null,
  providerId?: string | null,
  server?: string | null,
  options?: ProviderOptions | null,
): boolean => {
  // AeroShare friend (protocol "peer"): a read-only local replica with no quota
  // concept. Reporting "serves quota" suppresses the manual-total-bytes field
  // and the used-storage scan in the connection/edit form.
  // The Proton Drive CLI has no quota command, so its profiles keep the manual
  // cap; the native client reports the account's quota.
  if (protocol === "proton") return isNativeProton(protocol, options);
  if (protocol === "peer") return true;
  // MTP portable devices report real storage free/total from the device; the
  // manual cap and used-scan checkbox are noise on that form (live-test LT7).
  if (protocol === "mtp") return true;
  if (protocol === "swift") {
    return server ? hostOf(server) === "authenticate.blomp.com" : providerId === "blomp";
  }
  if (isNativeApiProtocol(protocol)) return !NATIVE_API_WITHOUT_QUOTA.has(protocol as string);
  if (protocol === "webdav") {
    const host = hostOf(server);
    if (providerId === "megacmd" || providerId === "megacmd-webdav") return true;
    if (providerId === "koofr" || host === "app.koofr.net") return true;
    if (
      providerId === "opendrive-webdav" ||
      host === "webdav.opendrive.com"
    ) {
      return true;
    }
    if (providerId === "yandexdisk-webdav" || host.startsWith("webdav.yandex.")) {
      return true;
    }
  }
  return false;
};

// Check if a provider supports storage quota queries
export const supportsStorageQuota = (type: ProviderType): boolean => {
  return [
    "mega",
    "googledrive",
    "dropbox",
    "onedrive",
    "box",
    "pcloud",
    "filen",
    "sftp",
    "webdav",
    "fourshared",
    "zohoworkdrive",
    "internxt",
    "kdrive",
    "jottacloud",
    "drime",
    "filelu",
    "koofr",
    "opendrive",
    "yandexdisk",
    "swift",
    "cloudinary",
    "backblaze",
    "twake",
    "dosya",
  ].includes(type);
};

/** Whether a Proton Drive connection goes through AeroFTP's native client
 *  (`proton_mode: 'native'`) rather than the official CLI. */
const isNativeProton = (protocol?: string | null, options?: ProviderOptions | null): boolean =>
  protocol === "proton" && options?.proton_mode === "native";

/** {@link supportsStorageQuota} for one connection: the native Proton Drive
 *  client reports its quota, which the type alone cannot tell from the CLI. */
export const connectionSupportsStorageQuota = (
  type: ProviderType,
  options?: ProviderOptions | null,
): boolean => supportsStorageQuota(type) || isNativeProton(type, options);

/**
 * S3 presets whose backend reports account usage on request. Tigris answers
 * `GET /?IncludeStats=true` with the bytes stored (no quota: paid accounts are
 * unlimited), so the bar shows used bytes alone. Asked when a session opens
 * and never after a transfer, because the call is billed like a listing.
 */
export const s3PresetReportsUsage = (
  protocol?: string | null,
  providerId?: string | null,
): boolean => protocol === "s3" && providerId === "tigris";

/**
 * S3 presets that have no object tagging: Fastly Object Storage answers 501
 * NotImplemented to the tagging calls (Tier 0, 2026-11-06), and the backend
 * refuses them as not supported. The file menu does not offer "Object Tags"
 * for these. A profile saved from the Custom S3 form carries no preset id and
 * still offers it; the backend refusal answers there.
 */
const S3_PRESETS_WITHOUT_OBJECT_TAGS = new Set<string>(["fastly"]);

export const s3PresetOffersObjectTags = (providerId?: string | null): boolean => {
  const preset = canonicalPresetId(providerId);
  return !preset || !S3_PRESETS_WITHOUT_OBJECT_TAGS.has(preset);
};

/**
 * Telnyx's access key id is the account API key, and a SigV4 presigned URL
 * carries it in `X-Amz-Credential`, so the backend refuses its share links.
 * The menu hides the entry for the preset and for any profile whose endpoint
 * is a Telnyx host (a Custom S3 profile carries no preset id): the same
 * domain-boundary match as `s3_vendor_limits.rs`.
 */
const isOnDomain = (server: string | null | undefined, domain: string): boolean => {
  const raw = (server ?? '').trim().toLowerCase();
  if (!raw) return false;
  const host = raw.replace(/^[a-z][a-z0-9+.-]*:\/\//, '').split(/[/:?#]/)[0].replace(/\.$/, '');
  return host === domain || host.endsWith(`.${domain}`);
};
const isTelnyxEndpoint = (server?: string | null): boolean => isOnDomain(server, 'telnyxcloudstorage.com');

/** Whether a saved S3 profile signs with a Telnyx API key: by preset or by address (`bridge_shared::is_telnyx_s3_profile`). */
export const isTelnyxS3Profile = (
  profile: Pick<ServerProfile, 'protocol' | 'providerId' | 'host' | 'options'>,
): boolean => profile.protocol === 's3'
  && (canonicalPresetId(profile.providerId) === 'telnyx'
    || isTelnyxEndpoint(profile.host) || isTelnyxEndpoint(profile.options?.endpoint));

/**
 * The user name a list may show for a saved profile. A Telnyx profile can hold
 * its API key there (one made as Custom S3, or saved before the form kept only
 * the key's label): it is shown masked, whatever the eye toggle says. The
 * profile keeps the key, which is what it signs with.
 */
export const shownUsername = (
  profile: Pick<ServerProfile, 'username' | 'protocol' | 'providerId' | 'host' | 'options'>,
): string => {
  const name = profile.username ?? '';
  return isTelnyxS3Profile(profile) && name.trim().startsWith('KEY') ? maskCredential(name) : name;
};

/** `shownUsername` of an open connection: what the AI chat tells the model and the debug panel shows. */
export const shownConnectionUsername = (
  params: Pick<ConnectionParams, 'username' | 'protocol' | 'providerId' | 'server' | 'options'>,
): string => shownUsername({ ...params, host: params.server });

/**
 * Whether the S3 file menu offers "Share Link". Not on Telnyx (see above), nor
 * on Dosya, whose gateway serves no presigned URL: the backend refuses both.
 * A Custom S3 profile names the address as its server or in `options.endpoint`.
 */
export const s3OffersShareLinks = (
  providerId?: string | null, server?: string | null, endpoint?: string | null,
): boolean =>
  !['telnyx', 'dosya-s3'].includes(canonicalPresetId(providerId) ?? '')
  && ![server, endpoint].some(address => isTelnyxEndpoint(address) || isOnDomain(address, 'dosya.dev'));

/**
 * What the Telnyx form writes when the key or the preset changes, or null for
 * nothing: the key as the secret and its label as `username`. A key saved in
 * `username` (a Custom S3 profile, `profile-add`) is moved, never replaced by
 * a label of the secret next to it: it is the one the profile signs with
 * (`bridge_shared::telnyx_api_key`). With no key nothing is written.
 */
export const telnyxFormCredentials = async (
  username: string,
  password: string,
): Promise<{ username: string; password: string } | null> => {
  const name = username.trim();
  const secret = password.trim();
  const named = name !== '' && !/^telnyx-[0-9a-f]{12}$/.test(name);
  if (named && name.startsWith('KEY')) {
    return { username: await telnyxProfileLabel(name), password: name };
  }
  if (!secret || (named && !secret.startsWith('KEY'))) return null;
  return { username: await telnyxProfileLabel(secret), password };
};

/**
 * The non-secret `username` of a Telnyx profile: `telnyx-` and the first 12
 * hex characters of SHA-256 of the trimmed API key, the label the Rust
 * `bridge_shared::telnyx_profile_label` gives an imported profile. The form
 * asks only the key (the secret); lists, search and dedup read this label, so
 * two profiles of one key are one account and the key is never shown.
 * An empty key gives an empty label.
 */
export const telnyxProfileLabel = async (apiKey: string): Promise<string> => {
  const key = apiKey.trim();
  if (!key) return '';
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(key));
  const hex = Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, '0')).join('');
  return `telnyx-${hex.slice(0, 12)}`;
};

// Whether a native share link can be made for a folder row. An object store
// signs a link for one object: its folders are key prefixes, so a link made
// for a folder row would sign the object of the same name, a file the user
// did not choose, whenever one exists beside the folder.
export const sharesFoldersByLink = (type: ProviderType): boolean =>
  !["s3", "backblaze", "azure"].includes(type);

// Check if a provider supports native share links
export const supportsNativeShareLink = (type: ProviderType): boolean => {
  return [
    "googledrive",
    "dropbox",
    "onedrive",
    "s3",
    "mega",
    "box",
    "pcloud",
    "zohoworkdrive",
    "filelu",
    "koofr",
    "opendrive",
    "yandexdisk",
    "github",
    "webdav",
    "azure",
    "kdrive",
    "drime",
    "immich",
    "imagekit",
    "uploadcare",
    "cloudinary",
    "backblaze",
    "dosya",
  ].includes(type);
};

// FTP/FTPS TLS encryption mode
export type FtpTlsMode =
  | "none"
  | "explicit"
  | "implicit"
  | "explicit_if_available";

// Provider-specific configuration options
export interface ProviderOptions {
  // S3-specific
  bucket?: string;
  region?: string;
  endpoint?: string; // For S3-compatible (MinIO, etc.)
  workspace_id?: string; // Dosya native: the workspace, read before `workspace` and `bucket` (utils/storageDedup.ts dosyaWorkspace)
  workspace?: string; // Dosya native: another spelling of `workspace_id` (CLI options, launch URLs)
  accountId?: string; // Cloudflare R2 account ID (used to compute endpoint)
  jurisdiction?: string; // Cloudflare R2 jurisdiction ("", "eu", "us"): part of the endpoint host, fixed at bucket creation
  allowCleartextEndpoint?: boolean; // S3: consent to an http:// endpoint that is not on this machine
  pathStyle?: boolean;
  storage_class?: string; // S3 default storage class for uploads
  sse_mode?: string; // S3 server-side encryption (AES256, aws:kms)
  sse_kms_key_id?: string; // S3 KMS key ARN for SSE-KMS
  sessionToken?: string; // AWS STS session token for temporary credentials (AssumeRole / SSO), issue #301
  launchSecret?: string; // a launch URL's opaque handle in place of a secret it found in the environment or the AWS chain: provider_connect reads the secret in Rust for that link's connection only; never saved in a profile
  roleArn?: string; // AWS STS AssumeRole: ARN of the role to assume, issue #301 Fase 2
  roleExternalId?: string; // AWS STS AssumeRole: ExternalId for cross-account protection
  roleSessionName?: string; // AWS STS AssumeRole: RoleSessionName audit label (default aeroftp-session)
  roleDurationSeconds?: number; // AWS STS AssumeRole: requested credential lifetime in seconds (900-43200)
  roleMfaSerial?: string; // AWS STS AssumeRole: MFA device serial/ARN (persisted identifier), issue #301
  roleMfaTokenCode?: string; // AWS STS AssumeRole: one-time MFA token code (single-use, NOT persisted), issue #301

  // WebDAV-specific
  anonymous?: boolean; // Skip auth headers for local WebDAV bridges

  // FTP/FTPS-specific
  tlsMode?: FtpTlsMode; // TLS encryption mode
  /** Where the WinSCP / FileZilla importers used to store the FTPS mode.
   *  Read as a fallback for `tlsMode` so a profile imported before they
   *  wrote `tlsMode` connects with its real mode (explicit on port 21). */
  ftpsMode?: FtpTlsMode;
  verifyCert?: boolean; // Verify server certificate (default: true)
  trustPasvAddress?: boolean; // FTP: use the address a PASV reply names (default: false, the control peer)
  /** Swift only. Accept a catalog-issued cleartext object-store endpoint after
   *  an HTTPS Keystone session. Undefined or false keeps the downgrade guard
   *  armed: the storage endpoint carries the bearer token, so a silent
   *  downgrade exposes the whole account. Only the Blomp preset sets it. */
  allowCleartextStorage?: boolean;

  // WebDAV-specific scheme override and optional base collection path.
  // "auto" (default): port 443 -> https, port 80 -> http, localhost / RFC1918
  // / *.local / Filen Desktop hostnames -> http on any port, otherwise https.
  // "http"/"https" force the scheme regardless of port.
  webdavScheme?: 'http' | 'https' | 'auto';
  basePath?: string;

  // SFTP-specific (SCP profiles store the first three)
  private_key_path?: string; // Path to SSH private key
  key_passphrase?: string; // Passphrase for encrypted keys
  timeout?: number; // Connection timeout in seconds
  /** SFTP only. `false` when the user turned off the SCP fallback (WinSCP's
   *  "SFTP only"); absent means a server with no SFTP is reached over SCP on
   *  the same connection, WinSCP's default. Never stored as `true`. */
  allowScpFallback?: boolean;

  // OAuth-specific (for Google Drive, Dropbox, OneDrive)
  clientId?: string;
  clientSecret?: string;

  // MEGA-specific
  save_session?: boolean;
  mega_mode?: "native" | "megacmd";
  session_expires_at?: number; // Timestamp (ms)
  logout_on_disconnect?: boolean;

  // Proton Drive: which client. Absent means the official CLI.
  proton_mode?: "cli" | "native";

  // Azure Blob Storage-specific
  container?: string;
  accountName?: string;
  accessKey?: string;
  sasToken?: string;

  // pCloud-specific
  pcloudRegion?: "us" | "eu";

  // Filen-specific
  two_factor_code?: string; // Optional single-use TOTP 2FA code (NOT persisted)
  totp_secret?: string;     // Optional persisted base32 TOTP secret. When set, the backend derives the 6-digit code on every connect via totp_helper. Used by Filen and MEGA.
  filen_api_key?: string;   // Optional Filen CLI API key. When set, the backend authenticates with it and skips the /v3/login call (and therefore the 2FA TOTP window). The password is still required for E2E decryption. SECURITY (issue #230): this is a long-lived secret and is NEVER persisted on the saved profile; on save it is moved to the secure vault under filen_api_key_<profileId> and ServerProfile.hasStoredFilenApiKey is set. It only appears here transiently while the connection form is open.
  filen_auth_version?: number; // Last observed Filen authVersion (v1/v2/v3)

  // kDrive-specific
  drive_id?: string; // Infomaniak kDrive numeric ID

  // OpenDrive-specific (#252): per-account default privacy applied to newly
  // created folders and uploaded files. Unset preserves the legacy behaviour
  // (folders created Private, files left as OpenDrive assigns).
  opendriveDefaultPrivacy?: 'private' | 'public' | 'hidden';

  // GitHub-specific
  githubAuthMode?: "authorize" | "pat" | "app";
  githubAppId?: string; // GitHub App ID (for bot mode)
  githubInstallationId?: string; // GitHub App Installation ID (for bot mode)
  githubPemPath?: string; // Local PEM path used to refresh installation tokens
  githubPemStored?: boolean; // true = PEM content is stored in vault (no file needed)
  githubTokenExpiresAt?: string; // ISO timestamp returned by GitHub for installation token expiry
  githubBranch?: string; // Optional branch override for repository browsing

  // Manual storage cap (item 4a). Many backends expose no quota-total
  // endpoint (raw FTP/FTPS/SFTP, most S3/WebDAV) and a few expose USED but
  // not TOTAL (Backblaze B2). This optional override (in bytes) lets the
  // user declare the account/plan cap so the usage bar and columns render.
  // The API total always wins; this is only the fallback when it is 0.
  manualTotalBytes?: number;

  // Item 4b: per-profile opt-in. When true, the explicit recursive "used
  // storage" scan runs once automatically on connect for backends with no
  // `used` API (FTP/S3/WebDAV). Default OFF: a no-quota profile with a
  // huge tree (e.g. a web project on FTP) must not pay a full walk on
  // every connect unless the user asked for it.
  autoScanUsedOnConnect?: boolean;

  // AeroShare (protocol "peer"): the local binding that lets a saved friend
  // profile reconnect to a received drive (design doc §8, Phase 1 task 11).
  // `server`/`host` carries the friend's AeroFTP-ID and `username` the alias;
  // these four describe the drive itself. Persisted on the friend's profile
  // JSON (no separate backend table for Phase 1) and forwarded to
  // provider_connect as peer_namespace/peer_ticket/peer_local_folder/peer_role.
  peerNamespace?: string;   // iroh-docs namespace id of the received drive
  peerTicket?: string;      // DocTicket (dial addresses + namespace) from the share link
  peerLocalFolder?: string; // absolute local folder the drive replicates into
  peerRole?: string;        // "replicator" (their drive, read) in Phase 1
  peerDriveName?: string;   // human label for the drive (display only)

  // InfiniCloud-specific
  infinicloud_mode?: "webdav" | "api"; // Connection mode: standard WebDAV or REST API with auto-discovery
  apiKey?: string; // InfiniCloud developer API key (128-bit hex)
  infinicloudNode?: string; // Discovered node server FQDN (set by discovery)
  infinicloudCapacityGb?: number; // Contract capacity in GB (set by discovery)
  infinicloudIntroduceCode?: string; // Referral code (set by discovery)
}

/** Where a saved profile points, as its fields are saved: nothing is filled in,
 *  because Rust compares them with the same fields of the profile as it is now. */
export interface SavedProfileTarget {
  protocol: string | null;
  providerId: string | null;
  host: string | null;
  port: number | null;
  username: string | null;
  endpoint: string | null;
}

export interface ConnectionParams {
  server: string;
  username: string;
  password: string;
  protocol?: ProviderType; // Default: 'ftp'
  port?: number; // Default based on protocol
  options?: ProviderOptions;
  displayName?: string; // Custom name for tab display
  providerId?: string; // Registry provider ID for logo display
  savedServerId?: string; // ServerProfile.id when connecting from a saved server (used by Cross-Profile Transfer)
  /** The saved profile's start folder (`initialPath` as written) in the read that decided the
   *  connect, kept by the session so a reconnect onto another folder still names it (review on #1712, D5).
   *  An empty string records the root. A missing snapshot lets older callers fall back to the opened path. */
  profileStart?: string | null;
  hasStoredSessionToken?: boolean; // the saved profile keeps an S3 session token in the vault, which Rust adds to the connect
  sendsSessionToken?: boolean; // whether this S3 connection sends a session token, where the fields above and the options do not say it: a launch link's AWS credentials, or a live login AeroCloud reuses. Never the token
  useSavedCredential?: boolean; // the password is the saved profile's (savedServerId) and stays in Rust: provider_connect reads it from the vault, so `password` is empty here and nothing keeps it in the page
  profileTarget?: SavedProfileTarget; // where that profile pointed when this connection was made: Rust gives its saved password only while it still points there. Set with `useSavedCredential` (`savedCredentialOf`)
}

export interface DownloadParams {
  expected_gui_target?: number;
  remote_path: string;
  local_path: string;
  modified?: string;
  use_delta?: boolean;
}

export interface UploadParams {
  expected_gui_target?: number;
  local_path: string;
  remote_path: string;
  use_delta?: boolean;
}

// Local file from filesystem (from backend)
export interface LocalFile {
  name: string;
  path: string;
  size: number | null;
  is_dir: boolean;
  modified: string | null;
}

// A file or folder the OS handed to the app (`open_request.rs`).
export interface OpenRequest {
  kind: 'vault' | 'keystore' | 'profiles' | 'archive' | 'local' | 'remoteUrl' | 'profile';
  path: string;
  /** The folder AeroFile shows: the parent of a file, a folder itself. */
  folder: string;
  /** The entry to select in `folder`; empty for a folder. A remote link
   *  enters it instead when the listing shows a folder (#1534). */
  name: string;
  isDir: boolean;
  protocol?: ProviderType;
  server?: string;
  port?: number;
  username?: string;
  password?: string;
  initialPath?: string;
  profileName?: string;
  /** The preset a launch URL resolves to (an S3 endpoint's vendor). */
  providerId?: string;
  /** Connection options a launch URL sets (bucket, region, ...). */
  options?: ProviderOptions;
  /** The AWS credentials behind `options.launchSecret` include a session token. */
  hasSessionToken?: boolean;
  /** A sign-in provider: `server` names the saved profile or account. */
  signIn?: boolean;
  /** Where the request came from: an OS-registered protocol handler
   *  (`--url-handler URL`), the CLI (`aeroftp <url>`), or the in-app
   *  Connect to URL dialog. Only `urlHandler` is untrusted: the app confirms
   *  it before any network, focus, navigation or secret lookup. Absent for
   *  requests from older backends: treated as trusted like the CLI. */
  origin?: 'urlHandler' | 'commandLine' | 'connectDialog';
}

// Transfer progress event from backend
export interface TransferProgress {
  transfer_id: string;
  filename: string;
  transferred: number;
  total: number;
  percentage: number;
  speed_bps: number;
  eta_seconds: number;
  direction: "download" | "upload" | "server-copy";
  total_files?: number; // When set, transferred/total are file counts (folder transfer)
  path?: string; // Full path for context
}

// Per-file delta stats emitted on `event_type === 'complete'` when the
// rsync delta path serviced the transfer (SFTP + key-auth + rsync on
// the remote). Absent for classic transfers and non-SFTP providers.
// `speedup` is rsync's per-file ratio; the directory-wide
// aggregate lives in `DeltaSavingsSummary`.
export interface DeltaTransferStats {
  bytes_sent: number;
  bytes_received?: number; // carries the data on a download
  total_size: number;
  speedup: number;
}

// Aggregated delta savings across a sync run, accumulated client-side
// from the stream of `DeltaTransferStats` carried on TransferEvent.
// `average_speedup` is recomputed as `total_size / total_bytes_sent`.
// Absent (summary never built) when no file used the delta path.
export interface DeltaSavingsSummary {
  files_using_delta: number;
  total_bytes_sent: number; // bytes on the wire, both ways
  total_size: number;
  bytes_saved: number; // total_size - total_bytes_sent (can be negative on overhead)
  average_speedup: number | null;
}

// Transfer event from backend (includes transfers and deletes)
export interface TransferEvent {
  event_type: // Transfer events
  | "start"
    | "scanning"
    | "progress"
    | "complete"
    | "error"
    | "cancelled"
    | "file_start"
    | "file_complete"
    | "file_error"
    | "file_skip"
    // Delete events
    | "delete_start"
    | "delete_complete"
    | "delete_cancelled"
    | "delete_error"
    | "delete_file_start"
    | "delete_file_complete"
    | "delete_file_error"
    | "delete_dir_complete";
  transfer_id: string;
  filename: string;
  direction: "download" | "upload" | "local" | "remote" | "cross-profile" | "delete" | "server-copy";
  message?: string;
  progress?: TransferProgress;
  path?: string; // Full path for context (file or folder)
  delta_stats?: DeltaTransferStats; // Present only when rsync delta serviced this transfer
  fallback_reason?: string; // Present only when delta was attempted, then fell back to classic
}

// AeroCrypt overlay binding (P3). When present and enabled, connecting this
// profile unlocks an encrypted overlay and presents the standard dual-panel
// transparently (decrypted names/sizes), Filen/MEGA-style, on any provider-API
// backend. The overlay password is NEVER stored in the profile JSON: it lives
// in the OS vault under aerocrypt_overlay_pw_<id> (mirrors hasStoredFilenApiKey),
// flagged by ServerProfile.hasStoredAeroCryptPassword.
// Spec: APPENDIX-AEROVAULT-STACK master plan §3.3/§3.6/§3.8.
// rclone-crypt: how a password or salt is written, as typed ('clear') or as
// rclone.conf keeps it ('obscured'). Recorded, never guessed from the value.
export type CryptSecretForm = "clear" | "obscured";

export interface AeroCryptOverlayBinding {
  enabled: boolean;
  kind: "aerocrypt" | "rclone-crypt"; // native (recommended) or interop (opens pre-existing rclone-crypt folders)
  remoteScope?: string; // "" / undefined = whole remote root; else a subfolder to encrypt
  localScope?: string; // bound local working folder: downloads land here, uploads source here
  localEncrypted?: boolean; // opt-in, schema-ready now, implementation deferred (P3b/P4)
  withHeader?: boolean; // true = write marker to remote; default undefined (treated as false = headerless)
  useDefaultSalt?: boolean; // opt-in public constant salt (D1); password alone opens headerless vaults (rclone parity). Entropy gate + attestation required in UI.
  filenameEncryption?: "standard" | "obfuscate" | "off"; // default "standard"
  directoryNameEncryption?: boolean; // rclone-crypt only (P3.3b): default true; native ignores it
  passwordForm?: CryptSecretForm; // rclone-crypt only: how the vault holds the password; undefined = not recorded (read automatically)
  saltForm?: CryptSecretForm; // rclone-crypt only: same, for the salt (password2)
  aead?: "auto" | "aes-256-gcm-siv" | "xchacha20-poly1305"; // native only; see master plan §5
}

/**
 * Stable identity for a saved MTP device profile (APPENDIX-DEVICE-PROFILES).
 * Prefer serial form; fall back to vid/pid (+ model) when serial is missing.
 * `canonical` is the compare/storage key (`mtp:serial=...` or `mtp:vidpid=...`).
 */
export interface DeviceFingerprint {
  kind: "mtp";
  serial?: string;
  /** USB vendor id as 4-digit uppercase hex when known. */
  vid?: string;
  /** USB product id as 4-digit uppercase hex when known. */
  pid?: string;
  model?: string;
  /** Canonical fingerprint string used for attach match. */
  canonical: string;
}

// Server profile for saved connections
export interface ServerProfile {
  id: string;
  name: string;
  host: string;
  port: number;
  username: string;
  password?: string; // DEPRECATED: migrated to secure credential store
  hasStoredCredential?: boolean; // true if password stored in OS keyring/vault
  hasStoredFilenApiKey?: boolean; // true if a Filen CLI API key is stored in the vault under filen_api_key_<id> (issue #230); the key itself is never persisted in options
  hasStoredSessionToken?: boolean; // true if an AWS STS session token is stored in the vault under aws_session_token_<id>; never persisted in options
  protocol?: ProviderType; // Default: 'ftp'
  initialPath?: string; // Initial remote directory to navigate after connection
  localInitialPath?: string; // Initial local directory for this project/server
  color?: string;
  lastConnected?: string;
  options?: ProviderOptions; // Provider-specific options (S3 bucket, etc.)
  persistModeCredentials?: boolean; // #215: remember each protocol mode's credentials across restarts (server_modes_<id>)
  aeroCryptOverlay?: AeroCryptOverlayBinding; // P3: encrypted-overlay binding (transparent dual-panel). Spec: master plan §3.3
  jianguoyunDavFolder?: 'present' | 'absent'; // Derived answer of the Jianguoyun `/dav` probe: the account has a real top-level `dav` folder ("present") or not ("absent"); absent key = unknown
  hasStoredAeroCryptPassword?: boolean; // true if the overlay password is stored in the vault under aerocrypt_overlay_pw_<id>
  hasStoredAeroCryptSalt?: boolean; // rclone-crypt only (P3.3b): true if the overlay salt/password2 is stored in the vault under aerocrypt_overlay_salt_<id>
  hasStoredAeroCryptKeyfilePath?: boolean; // AeroCrypt Tier 1: true if a keyfile path is stored in the vault under aerocrypt_overlay_keyfile_path_<id> (the path is a pointer, not a secret)
  providerId?: string; // Registry provider ID (e.g. 'cloudflare-r2', 'koofr')
  faviconUrl?: string; // Base64 data URL of detected project favicon
  customIconUrl?: string; // User-chosen custom icon (base64 data URL, highest priority)
  publicUrlBase?: string; // HTTP base URL for share link generation (e.g. https://www.example.com/)
  skipDeltaEligibilityPrompt?: boolean; // Suppress the classic fallback modal for this saved server
  /**
   * MTP device identity when `protocol === 'mtp'` (APPENDIX-DEVICE-PROFILES).
   * Connect is fingerprint match → `mtp_open_device`, not host+password.
   * For MTP rows, `host` may hold a human search string (model); `port` is 0;
   * username/password are unused.
   */
  deviceFingerprint?: DeviceFingerprint;
  /**
   * SITE command templates for an FTP/FTPS profile. Each line keeps its
   * holes (`{name}`, `{name:secret}`). A password is never stored here.
   */
  siteTemplates?: { id: string; name: string; line: string }[];
  // Last known storage quota cached after a successful connection. Used by the
  // detailed My Servers card layout to render a usage bar without requiring
  // a fresh authentication round-trip on every render. `totalSource` records
  // whether the cap came from the provider API or the manual override
  // (item 4a); `usedSource` whether `used` is an API figure or an explicit
  // recursive scan (item 4b). `used_at` timestamps the scan.
  lastQuota?: {
    used: number;
    total: number;
    fetched_at: string;
    totalSource?: "api" | "manual";
    usedSource?: "api" | "scan";
    used_at?: string;
    // Number of files counted by the last explicit scan (item 4b). Shown
    // next to the byte figure so the user can sanity-check the result.
    fileCount?: number;
    // Bytes consumed by retained file versions, when the provider reports it
    // (MEGAcmd `mega-df`). Drawn as a distinct segment on the usage bar
    // (#270 c.17207733). Undefined when unknown/unsupported.
    versioningBytes?: number;
  };
  // What the server said about its quota the last time it was asked: without
  // it, "never asked" and "has none" look alike once `lastQuota` is empty.
  lastQuotaStatus?: QuotaAnswer;
  // What the bucket said about its own default server-side encryption, cached
  // after a successful connection so the card can draw without a live
  // connection, exactly as `lastQuota` is. Native B2 only: it is the one road
  // that can tell the three answers apart, because Backblaze's S3-compatible
  // endpoint replies `AES256` for every bucket, configured or not.
  //
  // `state` is never a boolean. Two of the four states B2 can produce mean "we
  // do not know" (the key may not read the setting, or the payload is not a
  // documented shape), and a boolean would spell both as "not encrypted", which
  // Backblaze explicitly warns against. `reason` keeps them apart so a tooltip
  // can name a missing capability only when that is actually why.
  lastBucketEncryption?: {
    state: "on" | "off" | "unknown";
    reason?: "missing_capability" | "unrecognised_shape";
    // The type B2 named (e.g. `SSE-B2`) and the algorithm it named (e.g.
    // `AES256`). Present only with `state: "on"`, and absent when B2 named
    // none: a strength nobody told us is not a strength to display.
    mode?: string;
    algorithm?: string;
    source: "api";
    fetched_at: string;
  };
  // Aggregate compression telemetry from the last AeroVault op run against
  // this profile (Ehud #162). Feeds the optional, default-hidden "Saved"
  // and "Saved%" columns in My Servers and `aeroftp-cli profiles`.
  // `plaintext`/`compressed` are bytes; `ratio` is percent saved.
  lastCompression?: {
    plaintext: number;
    compressed: number;
    ratio: number;
    at: string;
  };
  // Outcome of the most recent connect attempt for this profile. When set
  // we display a standalone connect-failure marker on the My Servers card
  // (an alert triangle), so a closed Activity Log is no longer the only
  // feedback path for a failed login (#180 / 4486730822). This is profile
  // state, NOT a health status: `useProviderHealth` is unchanged and the
  // marker is rendered independently from the health dot/HealthRadial.
  // Cleared on the next successful connect to the same profile.
  lastConnectionError?: {
    timestamp: string;
    message: string;
  };
}

/**
 * Resolve the effective storage quota under the single rule shared by GUI
 * and CLI (item 4a). A user-set manual total is a TRUE override: when
 * present it wins even over an API-reported total. Rationale: SFTP statfs
 * (and similar) often reports the whole server disk, not the user's
 * allotment, so the explicit manual value must take precedence. Without a
 * manual value, behaviour is unchanged (API total, else nothing). `used`
 * is passed through (API value, or an explicit recursive scan: item 4b).
 */
export interface EffectiveQuota {
  used: number;
  total: number;
  totalSource: "api" | "manual" | "none";
}

export const resolveEffectiveQuota = (
  apiUsed: number,
  apiTotal: number,
  manualTotalBytes?: number,
): EffectiveQuota => {
  if (manualTotalBytes && manualTotalBytes > 0) {
    return { used: apiUsed, total: manualTotalBytes, totalSource: "manual" };
  }
  if (apiTotal > 0) {
    return { used: apiUsed, total: apiTotal, totalSource: "api" };
  }
  return { used: apiUsed, total: 0, totalSource: "none" };
};

// A manual total cap only applies to backends that do NOT serve their own
// quota; the connection form hides the field for quota-serving providers.
// When a provider later GAINS a real quota source (e.g. MEGAcmd via mega-df
// in v4.0.1), a previously-stored manual cap would wrongly override the real
// total: #275 reported a stale 1 GB cap rendering >100% red because the form
// no longer exposed the field to clear it. Ignore the stale cap for
// quota-serving providers so the API/mega-df total wins; raw FTP/SFTP/S3 and
// generic WebDAV keep the override (SFTP statfs reports whole-disk, not the
// user's allotment).
export const effectiveManualCap = (
  manualTotalBytes: number | undefined,
  protocol?: string | null,
  providerId?: string | null,
  server?: string | null,
  options?: ProviderOptions | null,
): number | undefined =>
  providerServesQuota(protocol, providerId, server, options) ? undefined : manualTotalBytes;

/**
 * A profile is quota-capable for the My Servers bar/columns when its
 * protocol natively exposes a quota OR the user set a manual total
 * override. This lets no-quota backends (FTP/FTPS/SFTP/S3/WebDAV) show a
 * bar once a manual cap (and a scanned `used`) exists.
 */
export const profileHasQuota = (server: {
  protocol?: ProviderType;
  providerId?: string | null;
  options?: ProviderOptions;
}): boolean =>
  connectionSupportsStorageQuota((server.protocol || "ftp") as ProviderType, server.options) ||
  s3PresetReportsUsage(server.protocol, server.providerId) ||
  !!(server.options?.manualTotalBytes && server.options.manualTotalBytes > 0);

// Crypt-overlay kind for a saved profile, or null when the profile has no
// enabled encrypted overlay binding. Drives the at-rest "Encrypted" markers
// in My Servers (corner shield + list badge + filter chip): 'aerocrypt' is the
// native overlay (emerald), 'rclone-crypt' is the interop lane (blue).
export type CryptOverlayKind = "aerocrypt" | "rclone-crypt";
export const getServerCryptOverlay = (
  server: Pick<ServerProfile, "aeroCryptOverlay">,
): CryptOverlayKind | null => {
  const ov = server.aeroCryptOverlay;
  return ov?.enabled ? ov.kind : null;
};

// Profile-aware protocol class. A saved profile with an enabled crypt overlay
// — native AeroCrypt OR interop rclone-crypt, at equal grade — classifies as
// "Crypt", a single shared family regardless of the transport underneath. This
// mirrors the card badge, which REPLACES the transport badge with the crypt
// identity for overlay profiles; the native/interop distinction lives in the
// badge color + cipher label, NOT in the class. Falls back to the transport
// class when no overlay is bound. Use this (not getProtocolClass) wherever a
// SAVED PROFILE is being classified for display/sort/grouping.
export const getProfileProtocolClass = (
  server: Pick<ServerProfile, "protocol" | "aeroCryptOverlay">,
): ProtocolClass => {
  if (getServerCryptOverlay(server) !== null) return "Crypt";
  return getProtocolClass((server.protocol || "ftp") as ProviderType);
};

// Session status for multi-tab management
export type SessionStatus =
  | "connected"
  | "disconnected"
  | "connecting"
  | "cached";

export interface AeroVaultOverlaySession {
  sessionId: string;
  vaultPath: string;
  source: "local" | "remote";
  remoteVaultPath?: string;
  remoteLocalPath?: string;
  mode: "browse";
  currentPath?: string;
}

// FTP Session for multi-session tabs (Hybrid Cache Architecture)
export interface FtpSession {
  id: string;
  serverId: string; // Display key (host/displayName): kept for backwards compat with favicon lookups
  savedServerId?: string; // ServerProfile.id when connecting from a saved server
  /** The account selection this tab was opened under, as the backend names it.
   *  Set once, when the tab opens: another account that selects the tab, or
   *  reconnects it, does not make it its own. Without one no agent sees it. */
  owner?: string;
  serverName: string; // Display name for tab
  status: SessionStatus;
  remotePath: string;
  localPath: string;
  remoteFiles: RemoteFile[]; // Cached file list
  localFiles: LocalFile[]; // Cached local files
  lastActivity: Date;
  connectionParams: ConnectionParams;
  providerId?: string; // Registry provider ID for logo display
  faviconUrl?: string; // Inherited from ServerProfile on connection
  customIconUrl?: string; // Inherited from ServerProfile on connection
  publicUrlBase?: string; // Inherited from ServerProfile for share link generation
  serverInitialPath?: string; // Inherited from ServerProfile for share link path resolution
  // Per-session navigation sync state
  isSyncNavigation?: boolean;
  syncBasePaths?: { remote: string; local: string } | null;
  // Per-session AeroVault overlay state (N1)
  aeroVaultOverlaySession?: AeroVaultOverlaySession | null;
  // Per-session AeroCrypt / rclone-crypt transparent overlay binding. The backend
  // keeps each unlocked vault addressable by its own vault_id, so every tab can
  // hold its own overlay independently. Stored here so switching/reconnecting to
  // a tab restores ITS overlay (the global vault-id mirror alone cannot, because
  // it only ever reflects one tab at a time).
  // `remoteScope` (CWP-20B): the plaintext-absolute folder the overlay is bound
  // to (empty/undefined => whole remote). Carried per-session so the scope-aware
  // path-bar badge and transfer routing can tell inside-scope (decrypted) from
  // outside-scope (plaintext) without leaking one tab's scope into another.
  cryptOverlay?: { vaultId: string; kind: 'rclone-crypt' | 'aerocrypt'; remoteScope?: string } | null;
  // Persistent overlay CAPABILITY of this tab (the saved profile's overlay kind),
  // set the moment an overlay tab connects and kept across lock/unlock so the
  // path-bar badge can render as a stateful toggle: grey while decrypting/locked,
  // lit when active. Distinct from `cryptOverlay` (the live unlocked vault, which
  // is cleared on lock). Cleared only on disconnect / switch-away.
  cryptOverlayKind?: 'rclone-crypt' | 'aerocrypt' | null;
  // The bound plaintext-absolute scope, kept across lock exactly like the kind
  // above ('' => whole remote). `cryptOverlay` is cleared on lock, so without
  // this the scope would fall back to '' — "the whole remote is the anchor" —
  // and a locked tab would render the in-scope toggle in every folder instead
  // of the 'Overlays Path' button. Cleared only on disconnect / switch-away.
  cryptOverlayScope?: string | null;
  // The start folder this tab's saved-profile connect opened and the endpoint
  // it opened it on, captured when the tab was made: the used-storage scan of
  // this profile reads it while the tab is active. Two tabs of one profile
  // can open different folders, so the capture belongs to the tab, not to the
  // profile; a later change of the saved `dav` answer does not move it.
  scanCapture?: import('./utils/legacyStartFolder').ScanCapture | null;
}

// State for managing multiple tabs
export interface TabsState {
  sessions: FtpSession[];
  activeSessionId: string | null;
}

// ============ Sync Types ============

export type SyncStatus =
  | "identical"
  | "local_newer"
  | "remote_newer"
  | "local_only"
  | "remote_only"
  | "conflict"
  | "size_mismatch";

export type SyncDirection =
  | "local_to_remote"
  | "remote_to_local"
  | "bidirectional";

export type SyncAction =
  | "upload"
  | "download"
  | "delete_local"
  | "delete_remote"
  | "skip"
  | "ask_user"
  | "keep_both";

export interface FileInfo {
  name: string;
  path: string;
  size: number;
  modified: string | null;
  is_dir: boolean;
  checksum: string | null;
  checksum_alg?: string | null;
}

export interface FileComparison {
  /** Exact baseline key selected by the classifier, never all NFC twins. */
  baseline_key?: string | null;
  /** Exact active recovery fence keys matched to this pair by the classifier. */
  recovery_fence_keys?: string[];
  /** Observed active intent tokens for `recovery_fence_keys` at compare time. */
  recovery_fence_tokens?: string[];
  local_relative_path?: string | null;
  remote_relative_path?: string | null;
  name_match_blocked?: boolean;
  relative_path: string;
  status: SyncStatus;
  local_info: FileInfo | null;
  remote_info: FileInfo | null;
  is_dir: boolean;
  sync_reason: string;
  /** True if this file existed in a previous sync index (for bisync delete detection) */
  previously_synced?: boolean;
}

/**
 * How many entries (and bytes) a recursive compare classified, including the
 * identical files the difference rows omit. The backend ships this next to
 * the rows so the Compare tab divides by what the scan examined instead of
 * by what the rows carry (which used to force every non-empty compare to
 * read as 100% out of sync). Field names match the Rust `CompareSummary`
 * serialization (snake_case).
 */
export interface CompareSummary {
  examined_count: number;
  identical_count: number;
  examined_bytes: number;
  identical_bytes: number;
}

/** A recursive compare answer: difference rows plus the summary above. */
export type ModifyWindow =
  | { kind: 'seconds'; secs: number }
  | { kind: 'size_only'; reason: 'ftp_list_dates' | 'no_comparable_time' };

export interface CompareReport {
  differences: FileComparison[];
  summary: CompareSummary;
  modify_window: ModifyWindow;
  /** Links and unreadable paths no row covers; absent when there are none. */
  left_out?: string[];
}

export type ConflictStrategy =
  | "ask"
  | "newer"
  | "older"
  | "larger"
  | "smaller"
  | "skip";

export interface CompareOptions {
  compare_timestamp: boolean;
  compare_size: boolean;
  compare_checksum: boolean;
  exclude_patterns: string[];
  error_correction?: {
    enabled: boolean;
    pct?: number;
    max_file_size?: number;
  } | null;
  direction: SyncDirection;
  delete_orphans?: boolean;
  conflict_strategy?: ConflictStrategy;
  min_size?: number;
  max_size?: number;
  min_age_secs?: number;
  max_age_secs?: number;
  versioning_strategy?: "disabled" | "trash_can" | "simple" | "staggered";
  /** Bandwidth schedule preset: off = manual limits, office = throttle 08-18, night = throttle 18-08 */
  bw_schedule?: "off" | "office" | "night";
}

export interface SyncIndexEntry {
  size: number;
  modified: string | null;
  is_dir: boolean;
  /** When this run uploaded the file: the remote date up to here is our stamp. */
  uploaded_at?: string;
}

export interface SyncIndex {
  version: number;
  last_sync: string;
  local_path: string;
  remote_path: string;
  /** The saved profile this index belongs to (absent: written before profiles were recorded, or without one). */
  profile_id?: string;
  files: Record<string, SyncIndexEntry>;
  /** Remote spelling of a local key, only when the two strings differ. */
  remote_spellings?: Record<string, string>;
  /** The intent clock when the backend read this index: a save carries it back, and is refused when a path it still holds was retired after that read. */
  read_seq?: number | null;
}

// ============ Sync Phase 2: Reliability Types ============

export type SyncErrorKind =
  | "network"
  | "auth"
  | "path_not_found"
  | "permission_denied"
  | "quota_exceeded"
  | "file_too_large"
  | "rate_limit"
  | "timeout"
  | "file_locked"
  | "disk_error"
  | "unknown";

export interface SyncErrorInfo {
  kind: SyncErrorKind;
  message: string;
  retryable: boolean;
  file_path: string | null;
}

export interface RetryPolicy {
  max_retries: number;
  base_delay_ms: number;
  max_delay_ms: number;
  timeout_ms: number;
  backoff_multiplier: number;
}

export type VerifyPolicy = "none" | "size_only" | "size_and_mtime" | "full";

export type CompressionMode = "auto" | "on" | "off";

export interface SyncProfile {
  id: string;
  name: string;
  builtin: boolean;
  direction: SyncDirection;
  compare_timestamp: boolean;
  compare_size: boolean;
  compare_checksum: boolean;
  exclude_patterns: string[];
  retry_policy: RetryPolicy;
  verify_policy: VerifyPolicy;
  delete_orphans: boolean;
  update_only?: boolean;
  parallel_streams: number;
  compression_mode: CompressionMode;
}

/**
 * Wire format for `.aeroftp-script` export/import (issue #133). Mirrors
 * `sync_script::AerosyncScriptProfile` on the Rust side.
 */
export interface AerosyncScriptProfile {
  profile: SyncProfile;
  local_path: string;
  remote_path: string;
  connect_profile: string | null;
  connect_url: string | null;
  dry_run: boolean;
  conflict_mode: string | null;
  track_renames: boolean;
  skip_matching: boolean;
  resync: boolean;
  watch: boolean;
  modify_window?: number;
  /** The Plan's versioned-backup folder at export time (#979). */
  backup_dir?: string | null;
}

export interface AerosyncImportScriptResult {
  profile: AerosyncScriptProfile;
  unmapped_fields: string[];
  warnings: string[];
  canonical_path: string;
  resolved_from_wrapper: boolean;
}

export interface AerosyncExportScriptResult {
  canonical_path: string;
  wrapper_path: string | null;
}

// Phase 3A+: Sync Scheduler
export type Weekday = "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun";

export interface TimeWindow {
  start_hour: number;
  start_minute: number;
  end_hour: number;
  end_minute: number;
  days: Weekday[];
}

export interface SyncSchedule {
  enabled: boolean;
  interval_secs: number;
  time_window: TimeWindow | null;
  paused: boolean;
  last_sync: string | null;
}

// Phase 3A+: Parallel Transfer
export type TransferAction = "upload" | "download" | "mkdir" | "delete";

export interface SyncTransferEntry {
  relative_path: string;
  action: TransferAction;
  local_path: string;
  remote_path: string;
  expected_size: number;
  is_dir: boolean;
}

export interface ParallelTransferError {
  relative_path: string;
  action: TransferAction;
  error: string;
  retryable: boolean;
}

export interface ParallelSyncResult {
  uploaded: number;
  downloaded: number;
  deleted: number;
  skipped: number;
  errors: ParallelTransferError[];
  duration_ms: number;
  streams_used: number;
}

// Phase 3A+: Watcher Status
export interface WatcherStatus {
  available: boolean;
  native_backend: string;
  inotify_capacity: {
    subdirectory_count: number;
    should_warn: boolean;
    should_fallback_to_poll: boolean;
  } | null;
}

// Transfer optimization hints (per-provider capabilities)
export interface TransferOptimizationHints {
  supports_multipart: boolean;
  multipart_threshold: number;
  multipart_part_size: number;
  multipart_max_parallel: number;
  supports_resume_download: boolean;
  supports_resume_upload: boolean;
  supports_server_checksum: boolean;
  preferred_checksum_algo: string | null;
  supports_compression: boolean;
  supports_delta_sync: boolean;
  delta_sync_eligible: boolean;
  delta_sync_active: boolean;
  delta_sync_note: string | null;
  // #347: documented per-provider limits; null when the provider documents none.
  max_file_size?: number | null;
  max_name_bytes?: number | null;
  max_name_chars?: number | null;
  max_path_bytes?: number | null;
  max_path_chars?: number | null;
}

// Transfer capability descriptor (mirrors Rust transfer_dag::TransferCapabilities)
export type Capability =
  | "unsupported"
  | "supported"
  | "supported_after_probe"
  | "experimental";

export interface TransferCapabilities {
  file_parallel: Capability;
  session_pool: Capability;
  strict_concurrent_range_download: Capability;
  resume_download: Capability;
  resume_upload: Capability;
  multipart_upload: Capability;
  offset_upload: Capability;
  upload_session: Capability;
  server_side_copy: Capability;
  list_parallel: Capability;
  batch_list: Capability;
  /** Optional for snapshots produced by older backends. Native multi-file I/O. */
  bulk_upload?: Capability;
  bulk_download?: Capability;
  server_checksum: Capability;
  atomic_rename: Capability;
  rate_limited_api: Capability;
  max_file_slots: number | null;
  max_chunk_slots: number | null;
  max_checker_slots: number | null;
  preferred_chunk_size: number | null;
}

export interface DeltaServerIdentity {
  protocol: ProviderType;
  host: string;
  port: number;
  username: string;
}

export interface DeltaEligibilityProbeResult {
  eligible: boolean;
  reason: string | null;
  /** A refusal the run must not go past (a pinned key that is not the login
   *  key, a rejected host key): the sync stops before any write (C2). */
  hard_error?: string | null;
  server_identity: DeltaServerIdentity | null;
}

// AeroCloud multiple pairs (store cloud_pairs.json)
export type CloudSyncDirection = 'bidirectional' | 'local_to_remote' | 'remote_to_local';

export interface CloudVersioningStrategy {
  type: 'disabled' | 'trash_can' | 'simple' | 'staggered';
  max_age_days?: number;
  max_copies?: number;
}

export interface CloudPathPair {
  id: string;
  name: string;
  local_path: string;
  remote_path: string;
  enabled: boolean;
  server_profile: string;
  server_profile_id?: string | null;
  // The account the pair belongs to, set by the backend alone.
  account?: string | null;
  protocol_type: string;
  connection_params: Record<string, unknown>;
  sync_direction: CloudSyncDirection;
  preserve_remote_deletes: boolean;
  update_only?: boolean;
  compress_enabled: boolean;
  compress_level: number;
  conflict_strategy: string;
  versioning_strategy: CloudVersioningStrategy;
  excluded_folders: string[];
  exclude_patterns: string[];
  last_sync: string | null;
}

export interface CloudPairsConfig {
  pairs: CloudPathPair[];
  parallel_pairs: boolean;
}

// AeroCloud overlay stack: per-config/pair AeroCompress wraps the optional
// profile-bound AeroCrypt layer at sync time.


// Sync Script Export (T-AEROSYNC-SCRIPT-EXPORT)
export type SyncScriptFormat = "bash" | "pwsh";

export interface SyncScriptMeta {
  schema: number;
  profile_id: string;
  profile_name: string;
  local_path: string;
  remote_path: string;
  direction: SyncDirection;
  delete_orphans: boolean;
  update_only?: boolean;
  modify_window?: number;
  exclude_patterns: string[];
  retries: number | null;
  retries_sleep: string | null;
  /** The Plan's versioned-backup folder at export time (#979). */
  backup_dir?: string | null;
}

// Sync Templates (#153)
export interface SyncTemplate {
  schema_version: number;
  name: string;
  description: string;
  created_by: string;
  path_patterns: { local: string; remote: string }[];
  profile: {
    direction: SyncDirection;
    compare_timestamp: boolean;
    compare_size: boolean;
    compare_checksum: boolean;
    delete_orphans: boolean;
    update_only?: boolean;
    parallel_streams: number;
    compression_mode: CompressionMode;
    /** Explicit Plan mode. Older files derive Backup, Mirror or Two-way from direction and deletes. */
    mode?: "mirror" | "backup" | "update" | "bisync";
    conflict_mode?: "newer" | "older" | "larger" | "smaller" | "rename" | "skip";
    versioned_backup?: { enabled: boolean; backup_dir: string };
    speed_mode?: "normal" | "fast" | "turbo" | "extreme" | "maniac";
    transfer_budget_mb?: number;
    error_correction?: { enabled: boolean; pct: number };
    /** Plan-tab verify policy. Absent on templates exported before v4.1.9. */
    verify_policy?: VerifyPolicy;
    /** Plan-tab canary trial. Absent when canary was off, or on older files. */
    canary?: { percent: number; selection: string };
  };
  exclude_patterns: string[];
  schedule: SyncSchedule | null;
}

// Rollback Snapshots (#154)
export interface SyncSnapshot {
  id: string;
  created_at: string;
  local_path: string;
  remote_path: string;
  files: Record<string, FileSnapshotEntry>;
}

export interface FileSnapshotEntry {
  size: number;
  modified: string | null;
  checksum: string | null;
  action_taken: string;
}

export interface RestoreSnapshotResult {
  restored_from_remote: number;
  restored_to_remote: number;
  skipped: number;
  failed: string[];
}

// Delta Sync (#155)
export interface DeltaResult {
  block_size: number;
  source_size: number;
  dest_size: number;
  copy_blocks: number;
  literal_bytes: number;
  total_delta_bytes: number;
  savings_ratio: number;
  should_use_delta: boolean;
}

export interface VerifyResult {
  path: string;
  passed: boolean;
  policy: VerifyPolicy;
  expected_size: number;
  actual_size: number | null;
  size_match: boolean;
  mtime_match: boolean | null;
  hash_match: boolean | null;
  message: string | null;
}

export type JournalEntryStatus =
  | "pending"
  | "in_progress"
  | "transferred"
  | "completed"
  | "failed"
  | "skipped"
  | "verify_failed";

export type SyncEcStatus =
  | "generated"
  | "verified"
  | "repaired"
  | "skipped_too_large"
  | "generate_failed"
  | "missing_sidecar"
  | "missing_expected_hash"
  | "verify_failed";

export interface SyncJournalEntry {
  intent_token?: string | null;
  recovery_fence_tokens?: string[];
  baseline_key?: string | null;
  source_path?: string | null;
  relative_path: string;
  overwrites_existing?: boolean;
  archive_state?: 'started' | 'archived' | null;
  archive_receipt?: string | null;
  source_size?: number | null;
  source_mtime?: string | null;
  source_sha256?: string | null;
  action: string;
  status: JournalEntryStatus;
  attempts: number;
  last_error: SyncErrorInfo | null;
  verified: boolean | null;
  bytes_transferred: number;
  ec_status?: SyncEcStatus | null;
  /** The local file as the sync index records it once the transfer completed (size, and the time a download left or an upload sent). A resumed run takes these for the transfers it skips. */
  local_size?: number | null;
  local_modified?: string | null;
  /** When an upload ended, for the same reason: the index dates it with this. */
  uploaded_at?: string | null;
  /** What the compare saw where this entry writes on this computer (no size: no file). Absent in older journals. `foundAs`: it was found there spelled this way. */
  seen_destination?: { size: number | null; modifiedMs: number | null; serverNewer?: boolean; foundAs?: string } | null;
}

export interface SyncJournal {
  intent_protocol?: number;
  id: string;
  created_at: string;
  updated_at: string;
  local_path: string;
  remote_path: string;
  /** The saved profile this journal belongs to, as on {@link SyncIndex}. */
  profile_id?: string;
  /** False or absent when the interrupted plan cannot safely be reconstructed. */
  resume_safe?: boolean;
  /** Opaque backend owner tag. Never a credential or a profile identity guess. */
  owner_binding?: string;
  backup_dir?: string | null;
  backup_stamp?: string | null;
  ec_enabled?: boolean;
  ec_pct?: number | null;
  ec_max_file_size?: number | null;
  remote_dirs?: string[];
  local_dirs?: string[];
  /** What the comparison left out (`CompareResult.leftOut`), for the result of a resumed run. Absent in older journals. */
  left_out?: string[];
  direction: SyncDirection;
  retry_policy: RetryPolicy;
  verify_policy: VerifyPolicy;
  entries: SyncJournalEntry[];
  completed: boolean;
}

export interface JournalSummary {
  local_path: string;
  remote_path: string;
  created_at: string;
  updated_at: string;
  total_entries: number;
  completed_entries: number;
  completed: boolean;
}

// Archive browsing types
export interface ArchiveEntry {
  name: string;
  size: number;
  compressedSize: number;
  isDir: boolean;
  isEncrypted: boolean;
  modified: string | null;
}

export type ArchiveType = "zip" | "7z" | "tar" | "rar";

export interface AeroVaultMeta {
  version: number;
  created: string;
  modified: string;
  description: string | null;
  fileCount: number;
}
