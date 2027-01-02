// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

//! Source-of-truth implementation of the My Servers Table dedup logic.
//!
//! Two profiles backed by the same physical disk (Koofr WebDAV + REST + S3,
//! Yandex Disk WebDAV + OAuth, multiple Wasabi buckets under the same access
//! key, ...) must collapse into a single entry when computing storage totals.
//! Otherwise the footer double- or triple-counts the same gigabytes.
//!
//! `dedup_key` produces a canonical string per profile. `aggregate` consumes a
//! list of profiles and returns both the global summary and a per-protocol
//! class breakdown.
//!
//! The TypeScript twin lives at `src/utils/storageDedup.ts` and must produce
//! the same output for the same input: `cargo test` cross-checks the six
//! canonical scenarios documented in the Phase 4 handoff.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Subset of `ServerProfile` consumed by the dedup algorithm. Both the CLI
/// (working on `serde_json::Value`) and the lib API (working on typed structs)
/// can build a `ProfileView` cheaply.
#[derive(Clone, Debug, Default)]
pub struct ProfileView<'a> {
    pub id: &'a str,
    pub protocol: &'a str,
    pub provider_id: Option<&'a str>,
    pub host: &'a str,
    pub port: u64,
    pub username: &'a str,
    pub used: Option<u64>,
    pub total: Option<u64>,
    /// The profile's saved `options`, read for the WebDAV scheme its
    /// connections use (`webdav_surface_extras`). `None` keys as a profile
    /// with no options.
    pub options: Option<&'a serde_json::Value>,
}

/// Canonical protocol class: mirrors `getProtocolClass` from `src/types.ts`.
#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ProtocolClass {
    OAuth,
    Api,
    WebDav,
    E2e,
    S3,
    Swift,
    Azure,
    Ftp,
    Ftps,
    Sftp,
    AeroCloud,
}

impl ProtocolClass {
    pub fn label(self) -> &'static str {
        match self {
            ProtocolClass::OAuth => "OAuth",
            ProtocolClass::Api => "API",
            ProtocolClass::WebDav => "WebDAV",
            ProtocolClass::E2e => "E2E",
            ProtocolClass::S3 => "S3",
            ProtocolClass::Swift => "Swift",
            ProtocolClass::Azure => "Azure",
            ProtocolClass::Ftp => "FTP",
            ProtocolClass::Ftps => "FTPS",
            ProtocolClass::Sftp => "SFTP",
            ProtocolClass::AeroCloud => "AeroCloud",
        }
    }
}

pub fn classify(protocol: &str) -> ProtocolClass {
    match protocol {
        "googledrive" | "googlephotos" | "dropbox" | "onedrive" | "box" | "pcloud"
        | "zohoworkdrive" | "yandexdisk" | "fourshared" => ProtocolClass::OAuth,
        "aerocloud" => ProtocolClass::AeroCloud,
        "filen" | "internxt" | "mega" => ProtocolClass::E2e,
        "webdav" => ProtocolClass::WebDav,
        "ftps" => ProtocolClass::Ftps,
        "ftp" => ProtocolClass::Ftp,
        // The same SSH server whichever of the two reaches it.
        "sftp" | "scp" => ProtocolClass::Sftp,
        "s3" => ProtocolClass::S3,
        "swift" => ProtocolClass::Swift,
        "azure" => ProtocolClass::Azure,
        _ => ProtocolClass::Api,
    }
}

/// Lowercase, trim, strip scheme, userinfo, `www.`, path, query and fragment.
/// Mirrors the TS `normalizeHost` helper.
pub fn normalize_host(raw: &str) -> String {
    let s = host_authority(raw);
    match s.strip_prefix("www.") {
        Some(stripped) => stripped.to_string(),
        None => s,
    }
}

/// The server's authority as every key reads it: no scheme, path, query,
/// fragment or userinfo, lowercased (ASCII). Unlike [`normalize_host`] it
/// keeps a leading `www.`: a WebDAV key reads it so, since `www.example.com`
/// and `example.com` can be two servers. Mirrors the TS `hostAuthority`.
fn host_authority(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    for scheme in [
        "https://",
        "http://",
        "webdavs://",
        "webdav://",
        "davs://",
        "dav://",
    ] {
        if s.starts_with(scheme) {
            s = s[scheme.len()..].to_string();
            break;
        }
    }
    // The authority ends at the path, the query or the fragment; none of
    // them names the server, and a query can carry a credential that a
    // dedup key printed by the logs must never hold. A backslash ends it
    // too, as it does for the URL the connection opens
    // (`https://a.example\@b.example/` reaches `a.example`).
    if let Some(end) = s.find(['/', '\\', '?', '#']) {
        s.truncate(end);
    }
    // URL userinfo (`user:pass@host`) is never part of the server identity
    // either.
    if let Some(at) = s.rfind('@') {
        s = s[at + 1..].to_string();
    }
    s
}

/// The port the scheme written in a WebDAV host names, read as
/// `WebDavConfig::from_provider_config` reads it: 80 for `http://`,
/// `webdav://` and `dav://`, 443 for `https://`, `webdavs://` and `davs://`,
/// nothing for a host without a scheme it knows. Mirrors the TS
/// `webDavSchemePort`.
fn webdav_scheme_port(raw_host: &str) -> Option<u64> {
    let (scheme, _) = raw_host.trim().split_once("://")?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "webdav" | "dav" => Some(80),
        "https" | "webdavs" | "davs" => Some(443),
        _ => None,
    }
}

/// The port a WebDAV host with no port of its own connects to: its scheme's
/// ([`webdav_scheme_port`]), 443 for a host with no scheme (the connect opens
/// those over https). Read from the host as written, before `normalize_host`
/// drops the scheme. Mirrors the TS `defaultWebDavPort`.
pub fn default_webdav_port(raw_host: &str) -> u64 {
    webdav_scheme_port(raw_host).unwrap_or(443)
}

/// First path segment of the server URL: for `https://dav.puter.com/alice`
/// that is `alice`, the Puter account the WebDAV root belongs to. Token auth
/// uses the literal username `-token` for every account, so without this the
/// dedup key cannot tell two Puter drives apart. Mirrors the TS `puterAccount`.
pub fn puter_account(raw_host: &str) -> String {
    let mut s = raw_host.trim().to_ascii_lowercase();
    for scheme in [
        "https://",
        "http://",
        "webdavs://",
        "webdav://",
        "davs://",
        "dav://",
    ] {
        if let Some(rest) = s.strip_prefix(scheme) {
            s = rest.to_string();
            break;
        }
    }
    // A query or fragment is not part of the path: an account named only
    // inside it is no account.
    if let Some(query) = s.find(['?', '#']) {
        s.truncate(query);
    }
    let Some(idx) = s.find('/') else {
        return String::new();
    };
    let raw = s[idx + 1..].split('/').next().unwrap_or("");
    // The URL holds the account percent-encoded (`a%40b`), the user name
    // decoded (`a@b`): decoded, both spellings of one account key alike.
    // Lowercased again after decoding: `%41lice` and `alice` are one account.
    let segment = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .map(|d| d.into_owned())
        .unwrap_or_else(|_| raw.to_string())
        .to_lowercase();
    // The form saves the default `https://dav.puter.com/{username}` as it
    // is: the placeholder names no account, the profile's user name does.
    if segment.contains("{username}") {
        return String::new();
    }
    segment
}

/// Lowercase + trim. Returns `None` for opaque tokens (long random strings)
/// where dedup would risk false positives. Mirrors `normalizeUser` (TS) and
/// `looksLikeOpaqueToken` from `src/utils/serverSubtitle.ts`.
pub fn normalize_user(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if looks_like_opaque_token(trimmed) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn looks_like_opaque_token(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.len() > 40 && !s.contains('@') && !s.contains(' ') {
        return true;
    }
    if s.len() >= 32 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    if s.len() >= 36
        && !s.contains('@')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return true;
    }
    false
}

/// SHA-256 of the access key, hex-truncated to 12 chars. Used to dedup S3
/// profiles without leaking the key into the dedup string.
pub fn access_key_hash(access_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(access_key.trim().as_bytes());
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    hex[..12].to_string()
}

/// WebDAV presets whose server URL is chosen by the user (self-hosted or
/// per-user node): nextcloud, seafile, infinicloud. Their dedup key must
/// carry the normalised host or the same user name on two servers collapses
/// into one drive. Mirrors the TS `USER_HOSTED_WEBDAV_PRESETS`.
pub fn is_user_hosted_webdav_preset(provider_id: Option<&str>) -> bool {
    matches!(provider_id, Some("nextcloud" | "seafile" | "infinicloud"))
}

/// Identify cloud-preset WebDAV providers (Koofr, InfiniCloud, Nextcloud, ...)
/// vs custom self-hosted WebDAV servers. The list mirrors `deriveProviderId`
/// and the registry presets recognised by the GUI.
pub fn is_webdav_preset(provider_id: Option<&str>) -> bool {
    matches!(
        provider_id,
        Some(
            "koofr-webdav"
                | "opendrive-webdav"
                | "pcloud-webdav"
                | "yandex-storage-webdav"
                | "infinicloud"
                | "nextcloud"
                | "seafile"
                | "cloudme"
                | "drivehq"
                | "mailru-cloud"
                | "jianguoyun"
                | "filelu-webdav"
                | "puter-webdav"
                | "lifetimecloud"
                | "murena"
                // Hosted Nextcloud presets on one fixed server: the account is
                // the user name, so the port a profile writes never splits it.
                | "felicloud"
                | "tabdigital"
                // Plain WebDAV presets on one fixed server (Dosya, GMX,
                // Mail.com): same account-per-user-name shape.
                | "dosya-webdav"
                | "gmx-webdav"
                | "mailcom-webdav"
        )
    )
}

/// Identify S3-preset providers (Backblaze, Wasabi, Cloudflare R2, ...) vs raw
/// `amazon-s3`/custom endpoints.
pub fn is_s3_preset(provider_id: Option<&str>) -> bool {
    matches!(
        provider_id,
        Some(
            "backblaze"
                | "wasabi"
                | "cloudflare-r2"
                | "idrive-e2"
                | "storj"
                | "mega-s4"
                | "digitalocean-spaces"
                | "alibaba-oss"
                | "tencent-cos"
                | "oracle-cloud"
                | "yandex-storage"
                | "filelu-s3"
                | "filebase"
                | "ibm-cos"
                | "tigris"
                | "fastly"
                | "neon-s3"
                | "coritan"
                | "dosya-s3"
                | "strg"
                | "telnyx"
                | "edge-storage"
                | "altare-u3"
                | "scaleway"
                | "linode-object-storage"
        )
    )
}

/// The server an S3 connection of `profile` opens, read by the resolver the
/// connection and the exports use (`resolve_export_endpoint`): the endpoint
/// option before the server field, the port only when it is not the normal one
/// of its scheme. `None` when the profile names no server, or one that opens
/// nothing. Only an Amazon S3 profile means Amazon without an address. Mirrors
/// the TS `s3Server`.
fn s3_server(profile: &ProfileView<'_>) -> Option<String> {
    let endpoint = crate::bridge_shared::resolve_export_endpoint(
        "s3",
        profile.host,
        u32::try_from(profile.port).unwrap_or(0),
        profile.username,
        profile.options,
        profile.provider_id,
    );
    match endpoint {
        Ok(Some(endpoint)) => Some(normalize_host(&endpoint.authority())),
        Ok(None) => (profile.provider_id == Some("amazon-s3") || !profile.host.trim().is_empty())
            .then(|| "s3.amazonaws.com".to_string()),
        Err(_) => None,
    }
    .filter(|server| !server.is_empty())
}

/// The preset a Custom S3 profile (or one with no preset id) belongs to by the
/// server it opens (`s3_server`): one access key on one service is one
/// account, whichever form saved the profile. `None` for a host outside the
/// shared table, for a preset that is itself keyed by its host, and without an
/// access key, when nothing says that two profiles are one account. Mirrors
/// the TS `s3PresetOfAddress`.
fn s3_preset_of_address(profile: &ProfileView<'_>) -> Option<&'static str> {
    if profile.username.trim().is_empty() {
        return None;
    }
    let server = s3_server(profile)?;
    let host = server.split(':').next().unwrap_or_default();
    crate::bridge_shared::s3_provider_for_host(host).filter(|id| is_s3_preset(Some(id)))
}

/// Cross-protocol provider families. Koofr exposes WebDAV + REST that map to
/// the same physical disk; OpenDrive does the same; pCloud has WebDAV + OAuth;
/// Yandex Disk has WebDAV + OAuth. When a profile belongs to
/// a known family AND the username is dedup-able, the key uses the `family:`
/// prefix so all surfaces of the same account collapse into one drive.
fn dedup_family(provider_id: Option<&str>, protocol: &str) -> Option<&'static str> {
    match (provider_id, protocol) {
        (Some("koofr-webdav") | Some("koofr"), _) => Some("koofr"),
        (_, "koofr") => Some("koofr"),
        (Some("opendrive-webdav") | Some("opendrive"), _) => Some("opendrive"),
        (_, "opendrive") => Some("opendrive"),
        (Some("pcloud-webdav") | Some("pcloud"), _) => Some("pcloud"),
        (_, "pcloud") => Some("pcloud"),
        // Yandex Object Storage is not the Disk, and its user name is an
        // access key, which only the S3 key hashes.
        (Some("yandex-storage-webdav") | Some("yandexdisk"), _) => Some("yandex"),
        (_, "yandexdisk") => Some("yandex"),
        (Some("filelu-webdav") | Some("filelu"), _) => Some("filelu"),
        (_, "filelu") => Some("filelu"),
        // Dosya WebDAV and SFTP sign in with the account email and a dos_
        // API key: one account, one drive. Dosya S3 is keyed by its access
        // key and stays out, as FileLu S3 does below.
        (Some("dosya-webdav") | Some("dosya-sftp"), _) => Some("dosya"),
        // FileLu S3 deliberately omitted: its access-key-based dedup cannot
        // reconcile with username-based WebDAV/REST without leaking the key.
        _ => None,
    }
}

const OAUTH_PROTOCOLS: &[&str] = &[
    "googledrive",
    "googlephotos",
    "dropbox",
    "onedrive",
    "box",
    "pcloud",
    "zohoworkdrive",
    "yandexdisk",
    "fourshared",
];

const NATIVE_API_PROTOCOLS: &[&str] = &[
    "mega",
    "filen",
    "internxt",
    "kdrive",
    "drime",
    "filelu",
    "koofr",
    "opendrive",
    "jottacloud",
    "github",
    "gitlab",
    "dosya",
];

/// The workspace a native Dosya profile reads: `workspace_id` or `workspace`
/// (CLI options, launch URLs), or `bucket` (the connection form and the rclone
/// import). Workspace ids are global (`ws_...`).
fn dosya_workspace(options: Option<&serde_json::Value>) -> Option<String> {
    let options = options?.as_object()?;
    ["workspace_id", "workspace", "bucket"]
        .iter()
        .filter_map(|key| options.get(*key)?.as_str())
        .map(|w| w.trim().to_ascii_lowercase())
        .find(|w| !w.is_empty())
}

/// True when `proto` is a provider's native REST API protocol (Koofr, kDrive,
/// MEGA, Filen, …) rather than a generic transport (webdav / s3 / ftp / sftp) or
/// an OAuth provider. Single source of truth for the "is this the REST API
/// mode?" question, mirroring the frontend's `isNativeApiProtocol`. The CLI
/// connection banner uses it to print a consistent `REST API` transport token
/// instead of the raw provider name, e.g. Koofr-over-API reads
/// `(REST API -> …)` to match Koofr-over-WebDAV's `(WEBDAV -> …)` (Ehud #277).
pub fn is_native_api_protocol(proto: &str) -> bool {
    NATIVE_API_PROTOCOLS.contains(&proto)
}

/// Compute the canonical dedup key for `profile`. See the Phase 4 handoff for
/// the per-category formula. The fallback is `id:<profileId>` so distinct
/// profiles never collapse by mistake.
///
/// # Aggregation-only (never identity)
///
/// For S3, the key embeds `access_key_hash(username)` (SHA-256, 12-char hex).
/// An **empty / whitespace-only** access key therefore hashes to a **constant**
/// value, so multiple keyless S3 surfaces share one tag. That is intentional:
/// storage-usage aggregation deliberately collapses multi-protocol / keyless
/// surfaces of the same logical drive into a single bucket.
///
/// **`dedup_key` MUST NOT be reused as an identity or relocation key.** Account
/// identity for cross-user Copy/Move is `relocate_identity_surface` plus the
/// credential fingerprint in `user_partitions` (EF-19 Baton-1 / F4). The
/// cross-user soft-warning path also filters empty-key S3 *before* tagging
/// (F5, EF-19(a)), see `cross_user_dedup_matches`.
/// Provider ids older profiles of a hosted Nextcloud preset carry, with the
/// preset they name. Mirrors the TS `LEGACY_HOSTED_NEXTCLOUD_IDS`.
const LEGACY_HOSTED_NEXTCLOUD_IDS: &[(&str, &str)] = &[
    ("tabdigital-webdav", "tabdigital"),
    ("felicloud-webdav", "felicloud"),
];

/// The port of the URL `WebDavConfig::from_provider_config` builds from a
/// WebDAV host, port and user name, as `url::Url` reads it: the port after the
/// host, else the scheme's. The user name fills a `{username}` placeholder as
/// it does on every connect, so a template opens what its expansion opens,
/// and `extra` is the one the surface hands the connect
/// (`webdav_surface_extras`): its `tls_mode` picks the scheme, its
/// `provider_id` the preset port a missing port falls back to. `None` when it
/// builds no URL a parser takes.
fn webdav_url_port(
    host: &str,
    port: Option<u16>,
    username: &str,
    extra: &SurfaceExtra,
) -> Option<u64> {
    let config = crate::providers::ProviderConfig {
        name: String::new(),
        provider_type: crate::providers::ProviderType::WebDav,
        host: host.to_string(),
        port,
        username: (!username.is_empty()).then(|| username.to_string()),
        password: None,
        initial_path: None,
        extra: extra.clone(),
    };
    let url = crate::providers::WebDavConfig::from_provider_config(&config)
        .ok()?
        .url;
    url::Url::parse(&url)
        .ok()?
        .port_or_known_default()
        .map(u64::from)
}

/// The port AeroCloud opens for a WebDAV profile, read by the connect's own
/// functions: `cloud_provider_factory::server_field_with_port` writes the
/// port field into the field when the field names no port of its own,
/// `parse_server_field_for` splits it as every reader does
/// (`util::endpoint::split_server_field`), and `WebDavConfig` builds the URL.
/// A saved `options.port` is not read for WebDAV (only an AeroCloud job's
/// own port is). Mirrors the TS `aeroCloudWebDavPort`.
fn aerocloud_webdav_port(
    raw_host: &str,
    field_port: u64,
    username: &str,
    extra: &SurfaceExtra,
) -> Option<u64> {
    let server = crate::cloud_provider_factory::server_field_with_port(
        raw_host,
        (field_port != 0).then_some(field_port),
    );
    let (host, port) = crate::cloud_provider_factory::parse_server_field_for(
        crate::providers::ProviderType::WebDav,
        &server,
    );
    // `profile_connection_extra` puts a preset's own server in an empty host.
    let host = crate::profile_loader::apply_webdav_profile_defaults(
        extra.get("provider_id").map(String::as_str),
        &host,
    )
    .unwrap_or(host);
    // A scheme URL is kept whole by the split: `direct_provider_config`
    // falls back to the profile's port field (`port`), then `WebDavConfig`.
    let port = port.or_else(|| u16::try_from(field_port).ok());
    webdav_url_port(&host, port, username, extra)
}

/// The bare `host:port` the GUI connect form splits into a host and a port
/// field before it connects (`splitInlineHostPort` in
/// `src/utils/launchUrlProfile.ts`): no scheme, no `/`, one `:` (or a
/// bracketed IPv6 host and one `:` after it) and a port from 1 to 65535
/// written without a leading zero. Mirrors that TS function.
fn split_inline_host_port(server: &str) -> Option<(&str, u16)> {
    if server.is_empty() || server.contains("://") || server.contains('/') {
        return None;
    }
    let port_of = |text: &str| -> Option<u16> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = text.parse::<u16>().ok()?;
        (port != 0 && port.to_string() == text).then_some(port)
    };
    if server.starts_with('[') {
        let end = server.find(']')?;
        if end <= 1 || server.as_bytes().get(end + 1) != Some(&b':') {
            return None;
        }
        let written = &server[end + 2..];
        if written.contains(':') {
            return None;
        }
        return Some((&server[..=end], port_of(written)?));
    }
    let colon = server.find(':')?;
    if colon == 0 || Some(colon) != server.rfind(':') {
        return None;
    }
    Some((&server[..colon], port_of(&server[colon + 1..])?))
}

/// The port the GUI opens for a saved WebDAV profile from My Servers
/// (`onSavedServerConnect`): the field goes to the connect whole
/// (`ProviderConnectionParams::to_provider_config` keeps a WebDAV field as
/// written, `connect_host`) with the port field, and `WebDavConfig` builds
/// the URL. Mirrors the TS `guiSavedWebDavPort`.
fn gui_saved_webdav_port(
    raw_host: &str,
    field_port: u64,
    username: &str,
    extra: &SurfaceExtra,
) -> Option<u64> {
    // The saved port is a `u16` there: a larger one never reaches the connect.
    webdav_url_port(
        raw_host,
        Some(u16::try_from(field_port).ok()?),
        username,
        extra,
    )
}

/// The port the GUI opens for a WebDAV profile from the connect form (Quick
/// Connect and the IntroHub form tabs, `handleConnect`): the form first
/// splits a bare `host:port` into the port field (`split_inline_host_port`),
/// then the connect reads it as from My Servers. So `nas.home:8443` on the
/// port field 443 opens 8443 here. Mirrors the TS `guiFormWebDavPort`.
fn gui_form_webdav_port(
    raw_host: &str,
    field_port: u64,
    username: &str,
    extra: &SurfaceExtra,
) -> Option<u64> {
    match split_inline_host_port(raw_host) {
        Some((host, port)) => gui_saved_webdav_port(host, u64::from(port), username, extra),
        None => gui_saved_webdav_port(raw_host, field_port, username, extra),
    }
}

/// The port MCP and the CLI open for a WebDAV profile: they hand the field
/// whole and the port field to `WebDavConfig`, the port field cut to 16 bits
/// as they read it (`as u16`: 65536 is 0, the default, 74979 is 9443).
/// Mirrors the TS `cliWebDavPort`.
fn cli_webdav_port(
    raw_host: &str,
    field_port: u64,
    username: &str,
    extra: &SurfaceExtra,
) -> Option<u64> {
    // `profile_connection_extra` puts a preset's own server in an empty host.
    let host = crate::profile_loader::apply_webdav_profile_defaults(
        extra.get("provider_id").map(String::as_str),
        raw_host,
    );
    webdav_url_port(
        host.as_deref().unwrap_or(raw_host),
        Some(field_port as u16),
        username,
        extra,
    )
}

/// The `extra` a WebDAV connect receives, as a surface builds it.
type SurfaceExtra = std::collections::HashMap<String, String>;

/// The `extra` each surface hands the WebDAV connect, as `(GUI, AeroCloud and
/// MCP/CLI)`. The GUI sends the preset id and the saved scheme alone
/// (`connectTlsMode`, read as `profile_security::gui_webdav_scheme`);
/// AeroCloud, MCP and the CLI build theirs in
/// `profile_loader::profile_connection_extra`, which also lends a preset's
/// default (`webdavScheme: http` for MEGAcmd and Filen Desktop) to a profile
/// that saves none, when the preset owns the profile's address. The scheme
/// moves the port only where the URL reads none (a `://` in a path or a
/// query): `nas.home/dav?next=https://x` on 8443 is 80 on `http` and 443 on
/// `auto`; the preset id gives a missing port the preset's (4443 for
/// MEGAcmd). Mirrors the TS `webDavSurfaceExtras`.
fn webdav_surface_extras(profile: &ProfileView<'_>) -> (SurfaceExtra, SurfaceExtra) {
    let empty = serde_json::Map::new();
    let options = profile
        .options
        .and_then(serde_json::Value::as_object)
        .unwrap_or(&empty);
    let mut gui = SurfaceExtra::new();
    if let Some(id) = profile
        .provider_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        gui.insert("provider_id".to_string(), id.to_string());
    }
    if let Some(scheme) = crate::profile_security::gui_webdav_scheme(options) {
        gui.insert("tls_mode".to_string(), scheme.to_string());
    }
    let saved = serde_json::json!({
        "protocol": profile.protocol,
        "providerId": profile.provider_id,
        "host": profile.host,
        "port": profile.port,
        "username": profile.username,
        "options": options,
    });
    let (extra, _) = crate::profile_loader::profile_connection_extra(
        &saved,
        crate::providers::ProviderType::WebDav,
        profile.host,
    );
    (gui, extra)
}

/// The server field the key reads its host from: `{username}` filled by the
/// connect's own `connection_manifest::expand_username_in_url`, so a template
/// keys as the host it names; a user name it refuses (one the host cannot
/// take) leaves the field as it is, since the connect opens nothing. Mirrors
/// the TS `keyHostSource`.
fn key_host_source(host: &str, username: &str) -> String {
    crate::connection_manifest::expand_username_in_url(host, username)
        .unwrap_or_else(|_| host.to_string())
}

/// The account part of a WebDAV key that carries an optional port: `:`
/// written `%3A`, so a user name never reads as a port (`8443:alice` on 443
/// is not `alice` on 8443). The name is lowercased (`normalize_user`), so an
/// upper-case `%3A` comes from a `:` alone: `8443%3Aalice` keys as
/// `8443%3aalice`. A profile with no user name keys by its id. Mirrors the TS
/// `webDavKeyAccount`.
fn webdav_key_account(user_norm: Option<&str>, id: &str) -> String {
    match user_norm {
        Some(user) => user.replace(':', "%3A"),
        None => format!("id:{id}"),
    }
}

/// The host (without its port) a WebDAV profile connects to and the ports
/// the surfaces open for it on main, each read through that surface's own
/// code: AeroCloud (`aerocloud_webdav_port`), the GUI from My Servers
/// (`gui_saved_webdav_port`), the GUI form (`gui_form_webdav_port`), MCP and
/// the CLI (`cli_webdav_port`). One port when every surface that builds a
/// URL opens the same; else every surface's port in that fixed order, `None`
/// for a surface that builds none, so two profiles share a key only when
/// each surface opens them on the same port (the same set in another order
/// is two servers). A scheme
/// the connect does not know, or a `://` in a path or a query, is read as the
/// builders read it: the whole field after their own scheme and the port
/// after it all, where the URL reads no port. With no URL from any surface
/// the port is the one written after the host, else the scheme's, else the
/// port field. A `{username}` in the host keys as the host it names
/// (`key_host_source`). The port is kept out of the host so `:8443` in the
/// host and in the port field key alike. Every surface reads the field by
/// the same port rule (`util::endpoint::read_server_field` and
/// `util::endpoint::webdav_scheme_url`), so the ports become one except for
/// a GUI form inline split. Mirrors the TS `effectiveWebDavEndpoint`.
fn effective_webdav_endpoint(profile: &ProfileView<'_>) -> (String, Vec<Option<u64>>) {
    // A WebDAV key keeps `www.` (`host_authority`, not `normalize_host`).
    let normalized = host_authority(&key_host_source(profile.host, profile.username));
    let (host, embedded_port) = match normalized.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), p.parse::<u64>().ok())
        }
        _ => (normalized, None),
    };
    let field_port = if profile.port == 0 {
        default_webdav_port(profile.host)
    } else {
        profile.port
    };
    let (raw, field, user) = (profile.host, profile.port, profile.username);
    let (gui, loader) = webdav_surface_extras(profile);
    let surfaces = vec![
        aerocloud_webdav_port(raw, field, user, &loader),
        gui_saved_webdav_port(raw, field, user, &gui),
        gui_form_webdav_port(raw, field, user, &gui),
        cli_webdav_port(raw, field, user, &loader),
    ];
    let mut opened: Vec<u64> = surfaces.iter().flatten().copied().collect();
    opened.sort_unstable();
    opened.dedup();
    let ports = match opened.as_slice() {
        [] => vec![Some(
            embedded_port
                .or_else(|| webdav_scheme_port(profile.host))
                .unwrap_or(field_port),
        )],
        [port] => vec![Some(*port)],
        _ => surfaces,
    };
    (host, ports)
}

/// The port part of a WebDAV key (`effective_webdav_endpoint`): none for 443
/// that every surface opens, the port when they agree on another, else every
/// surface's port in the fixed order joined by `~`, `-` for a surface that
/// opens none. Mirrors the TS `webDavPortLabel`.
fn webdav_port_label(ports: &[Option<u64>]) -> Option<String> {
    if ports == [Some(443)] {
        return None;
    }
    Some(
        ports
            .iter()
            .map(|port| port.map_or_else(|| "-".to_string(), |port| port.to_string()))
            .collect::<Vec<_>>()
            .join("~"),
    )
}

/// A hosted Nextcloud preset whose accounts live on separate regional
/// servers (tab.digital: `fie.nl.tab.digital` and its siblings). The same
/// username on two of them is two accounts, so its storage key keeps the
/// server. Held equal to `hostedPresetHasRegionalServers` in
/// `src/utils/storageDedup.ts`.
fn hosted_preset_has_regional_servers(provider_id: &str) -> bool {
    provider_id == "tabdigital"
}

/// The revision of the rules [`dedup_key`] keys a profile by. The cross-user
/// tags stored with each profile (`server_profiles.dedup_key`, made by
/// `user_partitions::profile_dedup_key`) are made by the rules of the build
/// that wrote them, so a change that gives a stored profile another key
/// raises this number, and the tags of every list are made again
/// (`user_partitions::refresh_profile_dedup_tags`) before any is matched.
/// Revision 2: a WebDAV key carries the ports the connection opens (#1718).
/// Revision 3: the cross-user tag keys the server field and user name as
/// saved, untrimmed, as the storage summary does, so a stored tag made from a
/// trimmed copy (`h.test/dav:123 ` read as `h.test/dav:123`) is made again;
/// and a WebDAV key reads a port field over 65535 as MCP and the CLI cut it,
/// writes a `:` in the user name as `%3A`, keys a `{username}` host as the
/// host it names (for the hosted Nextcloud presets too) and reads a `://` in
/// a path or a query as the builders do, with the `extra` each surface hands
/// the connect; and a WebDAV key keeps a leading `www.` of the host (#1718).
/// Revision 4: a WebDAV host written with a scheme and no port in its
/// authority connects to the port field (#1826 Requested #304), so its key
/// names that port.
/// Revision 5: an S3 profile without a preset whose host belongs to one
/// (`s3_preset_of_address`) keys like that preset, so a Custom S3 profile and
/// an import of the same account are one storage; and an `s3-host` key names
/// the address the connection opens (`s3_server`), its port included, or the
/// profile itself when there is none; and Yandex Object Storage keys like the
/// other S3 presets, no longer like Yandex Disk (#1854).
pub const DEDUP_KEY_REVISION: &str = "5";

pub fn dedup_key(profile: &ProfileView<'_>) -> String {
    // A stored alias (`fastly-object-storage`) keys like its preset, or one
    // account would count twice, once per spelling.
    let profile = &ProfileView {
        provider_id: profile
            .provider_id
            .map(crate::connection_manifest::canonical_preset_id),
        ..profile.clone()
    };
    // An S3 profile without a preset on a preset's host is that account.
    let profile = &ProfileView {
        provider_id: Some(profile)
            .filter(|p| p.protocol == "s3" && !is_s3_preset(p.provider_id))
            .and_then(s3_preset_of_address)
            .or(profile.provider_id),
        ..profile.clone()
    };
    // A generic Nextcloud profile on a hosted preset's domain (murena.io,
    // felicloud.com, tab.digital) is that preset's drive: it keys like the
    // preset, or the profile saved before the preset existed and the one an
    // rclone import names after the host (`nextcloud_preset_for_host`) count
    // one account twice.
    let profile = &ProfileView {
        provider_id: match profile.provider_id {
            // The host as every key reads it (`normalize_host`, the TS
            // `normalizeHost`), a `{username}` filled as the connect fills it
            // (`key_host_source`): a query or a path never decides the drive.
            Some("nextcloud") if profile.protocol == "webdav" => {
                crate::bridge_shared::nextcloud_preset_for_host(&normalize_host(&key_host_source(
                    profile.host,
                    profile.username,
                )))
                .map(crate::connection_manifest::canonical_preset_id)
                .or(profile.provider_id)
            }
            // The ids older profiles of a hosted Nextcloud preset were saved
            // with name that preset's one server: the same account.
            Some(legacy) => LEGACY_HOSTED_NEXTCLOUD_IDS
                .iter()
                .find(|(id, _)| *id == legacy)
                .map(|(_, preset)| *preset)
                .or(Some(legacy)),
            None => None,
        },
        ..profile.clone()
    };
    let proto = profile.protocol;
    let user_norm = normalize_user(profile.username);
    let user_or_id = || -> String {
        match &user_norm {
            Some(u) => u.clone(),
            None => format!("id:{}", profile.id),
        }
    };

    // Family-based dedup wins over per-protocol prefixes when both the family
    // and a usable username are available: that's the path that collapses
    // Koofr WebDAV + REST (or OpenDrive WebDAV + REST) to a single drive.
    if let (Some(family), Some(user)) = (dedup_family(profile.provider_id, proto), &user_norm) {
        return format!("family:{}:{}", family, user);
    }

    if OAUTH_PROTOCOLS.contains(&proto) {
        let pid = profile.provider_id.unwrap_or(proto);
        return format!("oauth:{}:{}", pid, user_or_id());
    }

    if proto == "webdav" {
        if profile.provider_id == Some("puter-webdav") {
            let account = puter_account(profile.host);
            // The account path is the drive identity, whichever auth method
            // the profile uses: password and token profiles of one account
            // must produce the same key.
            if !account.is_empty() {
                return format!("webdav:puter-webdav:{}", account);
            }
            // Token auth shares the literal username `-token`; with no
            // account path two Puter profiles cannot be told apart, so they
            // must not collapse into one drive.
            if user_norm.as_deref() == Some("-token") {
                return format!("id:{}", profile.id);
            }
            return format!("webdav:puter-webdav:{}", user_or_id());
        }
        if is_user_hosted_webdav_preset(profile.provider_id) {
            let pid = profile.provider_id.unwrap_or(proto);
            let (host, ports) = effective_webdav_endpoint(profile);
            let port_part = webdav_port_label(&ports)
                .map(|label| format!(":{label}"))
                .unwrap_or_default();
            return format!(
                "webdav:{}:{}{}:{}",
                pid,
                host,
                port_part,
                webdav_key_account(user_norm.as_deref(), profile.id)
            );
        }
        // A hosted Nextcloud preset is keyed by its account, not by its
        // host. A port other than the default names another endpoint, so it
        // stays in the key: the port the connection reaches
        // (`webdav_port_label`), 443 being one drive with no port at all,
        // another port another, both when the surfaces disagree. A preset whose accounts live on
        // separate regional servers (`hosted_preset_has_regional_servers`)
        // keeps the server too: one username on two of them is two accounts.
        if let Some(pid) = profile
            .provider_id
            .filter(|id| crate::bridge_shared::is_hosted_nextcloud_preset(id))
        {
            let (host, ports) = effective_webdav_endpoint(profile);
            let server = if hosted_preset_has_regional_servers(pid) {
                format!("{host}:")
            } else {
                String::new()
            };
            return match webdav_port_label(&ports) {
                None => format!(
                    "webdav:{}:{}{}",
                    pid,
                    server,
                    webdav_key_account(user_norm.as_deref(), profile.id)
                ),
                Some(label) => format!(
                    "webdav:{}:{}{}:{}",
                    pid,
                    server,
                    label,
                    webdav_key_account(user_norm.as_deref(), profile.id)
                ),
            };
        }
        if is_webdav_preset(profile.provider_id) {
            let pid = profile.provider_id.unwrap_or(proto);
            return format!("webdav:{}:{}", pid, user_or_id());
        }
        // A server of no preset is its host and the port the connection
        // opens (`webdav_port_label`), 443 left out as for the user-hosted
        // presets: the same host on another port is another server and
        // another quota.
        let (host, ports) = effective_webdav_endpoint(profile);
        let port_part = webdav_port_label(&ports)
            .map(|label| format!(":{label}"))
            .unwrap_or_default();
        return format!(
            "webdav-host:{}{}:{}",
            host,
            port_part,
            webdav_key_account(user_norm.as_deref(), profile.id)
        );
    }

    if proto == "s3" {
        if let Some(account) = crate::bridge_shared::telnyx_storage_account(
            profile.username,
            profile.provider_id,
            proto,
            profile.host,
            profile.options,
        ) {
            return format!("s3:telnyx:{}", access_key_hash(&account));
        }
        let access_hash = access_key_hash(profile.username);
        if is_s3_preset(profile.provider_id) {
            let pid = profile.provider_id.unwrap_or(proto);
            return format!("s3:{}:{}", pid, access_hash);
        }
        // A server of no preset is the address the connection opens, its port
        // included: two gateways on one host are two storages. Without an
        // address nothing says that two profiles are one account.
        return match s3_server(profile) {
            Some(server) => format!("s3-host:{server}:{access_hash}"),
            None => format!("id:{}", profile.id),
        };
    }

    if proto == "azure" {
        // `username` carries the storage account name in CLI/GUI flows.
        return format!("azure:{}", user_or_id());
    }

    if proto == "aerocloud" {
        // AeroCloud profiles always represent a single logical drive per id.
        return format!("aerocloud:{}", profile.id);
    }

    // Native Dosya signs in with a dos_ API key alone: the profile holds no
    // user, and the key is in the vault, out of a profile's reach. The
    // workspace is what the quota belongs to, so two profiles on one
    // workspace (two keys of it) are one drive; with none saved the key
    // picks the only workspace it reaches, which a profile cannot tell, so
    // it stays its own. Not the email family of WebDAV and SFTP: a native
    // profile has no email to join it on.
    if proto == "dosya" {
        return match dosya_workspace(profile.options) {
            Some(workspace) => format!("api:dosya:{workspace}"),
            None => format!("id:{}", profile.id),
        };
    }

    if NATIVE_API_PROTOCOLS.contains(&proto) {
        let pid = profile.provider_id.unwrap_or(proto);
        return format!("api:{}:{}", pid, user_or_id());
    }

    // Proton Drive, through the official CLI or the native client: one
    // account is one drive, keyed by the account. Not in
    // NATIVE_API_PROTOCOLS, which also names the CLI banner's REST API token.
    if proto == "proton" {
        return format!("api:proton:{}", user_or_id());
    }

    if matches!(proto, "ftp" | "ftps" | "sftp" | "scp") {
        let host = normalize_host(profile.host);
        let port = if profile.port == 0 {
            default_port(proto)
        } else {
            profile.port
        };
        // An SCP profile reaches the same SSH account as an SFTP one.
        let family = if proto == "scp" { "sftp" } else { proto };
        return format!("host:{}:{}:{}:{}", family, host, port, user_or_id());
    }

    format!("id:{}", profile.id)
}

fn default_port(proto: &str) -> u64 {
    match proto {
        "ftp" | "ftps" => 21,
        "sftp" | "scp" => 22,
        "webdav" => 443,
        _ => 0,
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ProtocolBreakdownRow {
    pub protocol_class: String,
    pub profiles: usize,
    pub unique: usize,
    pub used: u128,
    pub total: u128,
    pub quota_count: usize,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AggregateSummary {
    pub profiles: usize,
    pub unique_count: usize,
    pub total_used: u128,
    pub total_total: u128,
    pub deduped_quota_count: usize,
    pub by_protocol_class: Vec<ProtocolBreakdownRow>,
}

/// Whether the provider reads its own quota, so that a manual total saved on the
/// profile is one its form no longer shows. Mirrors the TS `providerServesQuota`.
pub fn serves_own_quota(
    protocol: &str,
    provider_id: Option<&str>,
    address: &str,
    options: Option<&serde_json::Value>,
) -> bool {
    // The host an address reaches. A path or a query can name any other one.
    let host = || {
        let address = address.trim();
        let parsed = if address.contains("://") {
            url::Url::parse(address)
        } else {
            url::Url::parse(&format!("https://{address}"))
        };
        parsed
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default()
    };
    match protocol {
        "proton" => {
            options.and_then(|options| options.get("proton_mode")?.as_str()) == Some("native")
        }
        "swift" if address.is_empty() => provider_id == Some("blomp"),
        "swift" => host() == "authenticate.blomp.com",
        "webdav" => {
            let host = host();
            matches!(
                provider_id,
                Some(
                    "megacmd"
                        | "megacmd-webdav"
                        | "koofr"
                        | "opendrive-webdav"
                        | "yandexdisk-webdav"
                )
            ) || matches!(host.as_str(), "app.koofr.net" | "webdav.opendrive.com")
                || host.starts_with("webdav.yandex.")
        }
        "peer" | "mtp" | "mega" | "box" | "pcloud" | "filen" | "internxt" | "kdrive" | "drime"
        | "filelu" | "koofr" | "opendrive" | "yandexdisk" | "googledrive" | "dropbox"
        | "onedrive" | "fourshared" | "zohoworkdrive" | "jottacloud" | "twake" | "dosya" => true,
        _ => false,
    }
}

/// Aggregate a list of profiles. Quotes are summed once per `dedup_key`; when
/// two profiles in the same group disagree on `used` or `total`, the maximum
/// is taken (conservative: never undercounts).
pub fn aggregate(profiles: &[ProfileView<'_>]) -> AggregateSummary {
    use std::collections::HashMap;

    #[derive(Default)]
    struct Bucket {
        used: u64,
        total: u64,
        protocol_classes: BTreeMap<ProtocolClass, ()>,
    }

    let mut buckets: HashMap<String, Bucket> = HashMap::new();
    let mut profile_class_buckets: BTreeMap<ProtocolClass, BTreeMap<String, ()>> = BTreeMap::new();
    let mut profile_class_counts: BTreeMap<ProtocolClass, usize> = BTreeMap::new();

    for p in profiles {
        let key = dedup_key(p);
        let class = classify(p.protocol);
        *profile_class_counts.entry(class).or_default() += 1;
        profile_class_buckets
            .entry(class)
            .or_default()
            .insert(key.clone(), ());

        let entry = buckets.entry(key).or_default();
        entry.protocol_classes.insert(class, ());
        // One profile may know the used space and another the total of the
        // same storage.
        entry.used = entry.used.max(p.used.unwrap_or(0));
        entry.total = entry.total.max(p.total.unwrap_or(0));
    }

    let mut total_used: u128 = 0;
    let mut total_total: u128 = 0;
    let mut deduped_quota_count: usize = 0;
    for bucket in buckets.values() {
        if bucket.total > 0 {
            total_used += bucket.used as u128;
            total_total += bucket.total as u128;
            deduped_quota_count += 1;
        }
    }

    // Per-protocol breakdown. Each profile contributes to the class derived
    // from its own protocol; quotas in each class come from the deduped
    // buckets that include that class. A bucket spanning multiple classes
    // (rare: only happens for cross-class dedup like Koofr) contributes its
    // single (used, total) pair to **each** class it touches, mirroring how
    // the TS aggregator surfaces the same drive in every protocol it served.
    let mut breakdown: Vec<ProtocolBreakdownRow> = Vec::new();
    for (class, profile_count) in profile_class_counts.iter() {
        let bucket_keys = profile_class_buckets
            .get(class)
            .cloned()
            .unwrap_or_default();
        let unique = bucket_keys.len();
        let mut class_used: u128 = 0;
        let mut class_total: u128 = 0;
        let mut class_quota_count: usize = 0;
        for key in bucket_keys.keys() {
            let Some(bucket) = buckets.get(key) else {
                continue;
            };
            if bucket.total > 0 {
                class_used += bucket.used as u128;
                class_total += bucket.total as u128;
                class_quota_count += 1;
            }
        }
        breakdown.push(ProtocolBreakdownRow {
            protocol_class: class.label().to_string(),
            profiles: *profile_count,
            unique,
            used: class_used,
            total: class_total,
            quota_count: class_quota_count,
        });
    }

    // Sort: classes with quota first (Total desc), then alphabetically.
    breakdown.sort_by(|a, b| match (a.total, b.total) {
        (0, 0) => a.protocol_class.cmp(&b.protocol_class),
        (0, _) => std::cmp::Ordering::Greater,
        (_, 0) => std::cmp::Ordering::Less,
        (x, y) => y.cmp(&x),
    });

    AggregateSummary {
        profiles: profiles.len(),
        unique_count: buckets.len(),
        total_used,
        total_total,
        deduped_quota_count,
        by_protocol_class: breakdown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn p<'a>(
        id: &'a str,
        protocol: &'a str,
        provider_id: Option<&'a str>,
        host: &'a str,
        port: u64,
        username: &'a str,
        used: Option<u64>,
        total: Option<u64>,
    ) -> ProfileView<'a> {
        ProfileView {
            id,
            protocol,
            provider_id,
            host,
            port,
            username,
            used,
            total,
            options: None,
        }
    }

    #[test]
    fn is_webdav_preset_recognizes_presets_and_rejects_raw() {
        for preset in [
            "koofr-webdav",
            "opendrive-webdav",
            "pcloud-webdav",
            "yandex-storage-webdav",
            "infinicloud",
            "nextcloud",
            "seafile",
            "cloudme",
            "drivehq",
            "mailru-cloud",
            "jianguoyun",
            "filelu-webdav",
            "puter-webdav",
            "lifetimecloud",
            "murena",
            "dosya-webdav",
            "gmx-webdav",
            "mailcom-webdav",
        ] {
            assert!(
                is_webdav_preset(Some(preset)),
                "{preset} must be a WebDAV preset"
            );
        }
        assert!(!is_webdav_preset(Some("custom-webdav")));
        assert!(!is_webdav_preset(Some("generic")));
        assert!(!is_webdav_preset(None));
    }

    /// One Telnyx key is one storage, held as the key (a Custom S3 profile of
    /// the form) or as its label (the CLI, an import, the preset). Mirrors the
    /// TS test of the same name.
    #[test]
    fn a_telnyx_key_and_its_label_are_one_storage() {
        let label = crate::bridge_shared::telnyx_profile_label("KEY123");
        let endpoint = serde_json::json!({
            "endpoint": "https://us-central-1.telnyxcloudstorage.com"
        });
        let key = |username: &str, provider: &str, host: &str, options| {
            dedup_key(&ProfileView {
                id: "p",
                protocol: "s3",
                provider_id: Some(provider),
                host,
                port: 443,
                username,
                used: None,
                total: None,
                options,
            })
        };
        let one = key(&label, "telnyx", "", None);
        assert!(!one.contains("KEY123"), "{one}");
        for other in [
            key("KEY123", "custom-s3", "", Some(&endpoint)),
            key(&label, "custom-s3", "", Some(&endpoint)),
            key(
                " KEY123 ",
                "custom-s3",
                "eu-central-1.telnyxcloudstorage.com",
                None,
            ),
        ] {
            assert_eq!(other, one);
        }
        assert_ne!(key("KEY124", "telnyx", "", None), one);
        // Another service with a key of that shape is no Telnyx account.
        assert_ne!(key("KEY123", "custom-s3", "s3.example.com", None), one);
    }

    #[test]
    fn is_s3_preset_recognizes_presets_and_rejects_raw() {
        for preset in [
            "backblaze",
            "wasabi",
            "cloudflare-r2",
            "idrive-e2",
            "storj",
            "mega-s4",
            "digitalocean-spaces",
            "alibaba-oss",
            "tencent-cos",
            "oracle-cloud",
            "yandex-storage",
            "filelu-s3",
            "filebase",
            "ibm-cos",
            "tigris",
            "fastly",
            "neon-s3",
            "coritan",
            "dosya-s3",
            "strg",
            "telnyx",
            "edge-storage",
            "altare-u3",
            "scaleway",
            "linode-object-storage",
        ] {
            assert!(is_s3_preset(Some(preset)), "{preset} must be an S3 preset");
        }
        assert!(!is_s3_preset(Some("amazon-s3")));
        assert!(!is_s3_preset(Some("custom-s3")));
        assert!(!is_s3_preset(None));
    }

    #[test]
    fn classify_gives_swift_its_own_class() {
        // Mirrors the frontend's getProtocolClass: the same saved profile must
        // read "Swift" in the GUI badge and in `profiles --json`, not "API".
        assert_eq!(classify("swift"), ProtocolClass::Swift);
        assert_eq!(classify("swift").label(), "Swift");
        assert_eq!(classify("s3"), ProtocolClass::S3);
    }

    #[test]
    fn case1_koofr_webdav_and_rest_collapse_to_one_drive() {
        // Two Koofr profiles backed by the same account but exposed via WebDAV
        // and the native REST API. The provider family lookup keys them on
        // `family:koofr:<user>`, so the deduped quota counts only once.
        let profiles = [
            p(
                "k1",
                "webdav",
                Some("koofr-webdav"),
                "https://app.koofr.net/dav/Koofr",
                443,
                "user@example.com",
                Some(2_000_000_000),
                Some(10_000_000_000),
            ),
            p(
                "k2",
                "koofr",
                Some("koofr"),
                "",
                0,
                "user@example.com",
                Some(2_000_000_000),
                Some(10_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 2);
        assert_eq!(summary.unique_count, 1);
        // The two surfaces of the same disk together with their identical
        // quota readings sum once, not twice.
        assert_eq!(summary.total_used, 2_000_000_000);
        assert_eq!(summary.total_total, 10_000_000_000);
        assert_eq!(summary.deduped_quota_count, 1);
        let key = dedup_key(&profiles[0]);
        assert_eq!(key, "family:koofr:user@example.com");
        assert_eq!(dedup_key(&profiles[0]), dedup_key(&profiles[1]));
    }

    /// Two profiles of one Proton account (the CLI and the native client,
    /// or a profile imported from rclone beside the one created here) are
    /// one drive; another account stays apart.
    #[test]
    fn proton_profiles_of_one_account_are_one_drive() {
        let cli = p(
            "c",
            "proton",
            None,
            "drive.proton.me",
            443,
            "Someone@Proton.me",
            None,
            None,
        );
        let native = p(
            "n",
            "proton",
            None,
            "drive.proton.me",
            443,
            "someone@proton.me",
            None,
            None,
        );
        let other = p(
            "o",
            "proton",
            None,
            "drive.proton.me",
            443,
            "other@proton.me",
            None,
            None,
        );
        assert_eq!(dedup_key(&cli), dedup_key(&native));
        assert_eq!(dedup_key(&native), "api:proton:someone@proton.me");
        assert_ne!(dedup_key(&native), dedup_key(&other));
        assert!(
            !is_native_api_protocol("proton"),
            "the CLI banner keeps its token"
        );
    }

    #[test]
    fn dosya_webdav_and_sftp_of_one_email_are_one_drive_and_s3_stays_apart() {
        // WebDAV and SFTP both sign in with the account email (SFTP reads its
        // letter case, the key does not), so they are one drive. The S3
        // preset signs in with an access key that cannot be tied to the
        // email, so it keeps its own key.
        let profiles = [
            p(
                "dw",
                "webdav",
                Some("dosya-webdav"),
                "https://api.dosya.dev/webdav/",
                443,
                "alice@example.com",
                Some(1_000),
                Some(5_000),
            ),
            p(
                "ds",
                "sftp",
                Some("dosya-sftp"),
                "sftp.dosya.dev",
                2222,
                "Alice@Example.com",
                Some(1_000),
                Some(5_000),
            ),
            p(
                "d3",
                "s3",
                Some("dosya-s3"),
                "https://api.dosya.dev/s3",
                443,
                "DOSYAKEY0123456789",
                None,
                None,
            ),
        ];
        assert_eq!(dedup_key(&profiles[0]), "family:dosya:alice@example.com");
        assert_eq!(dedup_key(&profiles[0]), dedup_key(&profiles[1]));
        assert!(dedup_key(&profiles[2]).starts_with("s3:dosya-s3:"));
        let summary = aggregate(&profiles[..2]);
        assert_eq!(summary.unique_count, 1);
        assert_eq!(summary.total_used, 1_000);
        // Another account on the same gateway is another drive.
        let other = p(
            "ds2",
            "sftp",
            Some("dosya-sftp"),
            "sftp.dosya.dev",
            2222,
            "bob@example.com",
            None,
            None,
        );
        assert_ne!(dedup_key(&other), dedup_key(&profiles[1]));
    }

    #[test]
    fn pcloud_webdav_and_oauth_same_email_collapse() {
        // A pCloud profile reached via the WebDAV preset and the same account
        // reached via OAuth must key on `family:pcloud:<email>` so the storage
        // footer counts the drive once. Region (US vs EU endpoint) is
        // irrelevant: the family key ignores the host.
        let profiles = [
            p(
                "pw",
                "webdav",
                Some("pcloud-webdav"),
                "https://ewebdav.pcloud.com",
                443,
                "user@example.com",
                Some(3_000_000_000),
                Some(10_000_000_000),
            ),
            p(
                "po",
                "pcloud",
                Some("pcloud"),
                "",
                0,
                "User@Example.com",
                Some(3_000_000_000),
                Some(10_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 2);
        assert_eq!(summary.unique_count, 1);
        assert_eq!(summary.total_used, 3_000_000_000);
        assert_eq!(summary.total_total, 10_000_000_000);
        assert_eq!(summary.deduped_quota_count, 1);
        assert_eq!(dedup_key(&profiles[0]), "family:pcloud:user@example.com");
        assert_eq!(dedup_key(&profiles[0]), dedup_key(&profiles[1]));
    }

    #[test]
    fn case2_filen_with_different_users_two_keys() {
        let profiles = [
            p(
                "f1",
                "filen",
                Some("filen"),
                "",
                0,
                "alice@proton.me",
                Some(1_000_000),
                Some(1_000_000_000),
            ),
            p(
                "f2",
                "filen",
                Some("filen"),
                "",
                0,
                "bob@proton.me",
                Some(2_000_000),
                Some(1_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 2);
        assert_eq!(summary.unique_count, 2);
        assert_eq!(summary.total_used, 3_000_000);
        assert_eq!(summary.total_total, 2_000_000_000);
    }

    #[test]
    fn case3_sftp_same_host_different_ports_two_keys() {
        let profiles = [
            p("s1", "sftp", None, "nas.local", 22, "axp", None, None),
            p("s2", "sftp", None, "nas.local", 2222, "axp", None, None),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 2);
        assert_eq!(summary.unique_count, 2);
    }

    /// A scan gives the used space without a total, a manual total comes
    /// without a reading, and both can be of one storage.
    #[test]
    fn the_used_space_and_the_total_of_one_storage_are_joined() {
        let sftp = |id, used, total| p(id, "sftp", None, "nas.local", 22, "axp", used, total);
        let read = |profiles: &[ProfileView<'_>]| {
            let summary = aggregate(profiles);
            assert_eq!(summary.unique_count, 1);
            let class = &summary.by_protocol_class[0];
            let figures = (
                summary.total_used,
                summary.total_total,
                summary.deduped_quota_count,
            );
            assert_eq!((class.used, class.total, class.quota_count), figures);
            figures
        };
        let capped = sftp("b", None, Some(1000));
        for no_total in [None, Some(0)] {
            let scanned = sftp("a", Some(700), no_total);
            for profiles in [
                [scanned.clone(), capped.clone()],
                [capped.clone(), scanned.clone()],
            ] {
                assert_eq!(read(&profiles), (700, 1000, 1), "{profiles:?}");
            }
            assert_eq!(read(&[scanned]), (0, 0, 0), "no total, no sum");
        }
        assert_eq!(read(&[capped]), (0, 1000, 1), "a manual total alone");
    }

    /// The same answers as the TS `providerServesQuota`.
    #[test]
    fn the_providers_that_read_their_own_quota() {
        let native = serde_json::json!({ "proton_mode": "native" });
        let cli = serde_json::json!({ "proton_mode": "cli" });
        for (protocol, provider, address, options, serves) in [
            ("googledrive", None, "", None, true),
            ("dosya", None, "", None, true),
            ("proton", None, "", Some(&native), true),
            ("proton", None, "", Some(&cli), false),
            ("webdav", Some("koofr"), "", None, true),
            ("webdav", None, "https://app.koofr.net:443/dav", None, true),
            ("webdav", None, "WEBDAV.Yandex.ru", None, true),
            (
                "webdav",
                None,
                "https://dav.example.com/app.koofr.net",
                None,
                false,
            ),
            ("webdav", None, "https://app.koofr.net:bad", None, false),
            ("swift", Some("blomp"), "", None, true),
            ("swift", Some("blomp"), " ", None, false),
            (
                "swift",
                None,
                "https://authenticate.blomp.com/v3",
                None,
                true,
            ),
            (
                "swift",
                Some("blomp"),
                "https://keystone.example.com",
                None,
                false,
            ),
            ("azure", None, "", None, false),
            ("s3", None, "s3.example.com", None, false),
        ] {
            assert_eq!(
                serves_own_quota(protocol, provider, address, options),
                serves,
                "{protocol} {address} {options:?}"
            );
        }
    }

    #[test]
    fn case4_wasabi_same_access_key_dedups_to_one() {
        // Two Wasabi profiles with the same access key (different bucket
        // names captured in `options`, irrelevant for dedup) collapse to one.
        let profiles = [
            p(
                "w1",
                "s3",
                Some("wasabi"),
                "s3.wasabisys.com",
                443,
                "AKIAEXAMPLE12345",
                Some(50_000_000_000),
                Some(1_000_000_000_000),
            ),
            p(
                "w2",
                "s3",
                Some("wasabi"),
                "s3.eu-west-1.wasabisys.com",
                443,
                "AKIAEXAMPLE12345",
                Some(50_000_000_000),
                Some(1_000_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 2);
        assert_eq!(summary.unique_count, 1);
        // Quotas counted once thanks to dedup, not summed twice.
        assert_eq!(summary.total_used, 50_000_000_000);
        assert_eq!(summary.total_total, 1_000_000_000_000);
        assert_eq!(summary.deduped_quota_count, 1);
    }

    #[test]
    fn case5_oauth_with_email_username_keyed_by_email() {
        let profiles = [
            p(
                "o1",
                "googledrive",
                Some("googledrive"),
                "",
                0,
                "user@gmail.com",
                Some(1_000_000),
                Some(15_000_000_000),
            ),
            p(
                "o2",
                "googledrive",
                Some("googledrive"),
                "",
                0,
                "user@gmail.com",
                Some(1_000_000),
                Some(15_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        // Two profiles, same email -> same dedup key.
        assert_eq!(summary.unique_count, 1);
        let key = dedup_key(&profiles[0]);
        assert!(key.starts_with("oauth:googledrive:"));
        assert!(key.contains("user@gmail.com"));
    }

    #[test]
    fn puter_token_profiles_of_two_accounts_stay_two_drives() {
        // Token auth uses the literal username `-token` for every account;
        // the account lives in the server URL path, so the key must carry it
        // or alice and bob collapse into one drive.
        let profiles = [
            p(
                "p1",
                "webdav",
                Some("puter-webdav"),
                "https://dav.puter.com/alice",
                443,
                "-token",
                Some(1_000_000),
                Some(25_000_000),
            ),
            p(
                "p2",
                "webdav",
                Some("puter-webdav"),
                "dav.puter.com/bob",
                443,
                "-token",
                Some(2_000_000),
                Some(25_000_000),
            ),
        ];
        assert_eq!(dedup_key(&profiles[0]), "webdav:puter-webdav:alice");
        assert_eq!(dedup_key(&profiles[1]), "webdav:puter-webdav:bob");
        // Password auth of the same account produces the same key: the
        // account path is the identity, not the auth username.
        let alice_password = p(
            "p1b",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com/alice",
            443,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&alice_password), dedup_key(&profiles[0]));
        let summary = aggregate(&profiles);
        assert_eq!(summary.unique_count, 2);
        assert_eq!(summary.total_used, 3_000_000);
    }

    #[test]
    fn every_spelling_of_one_puter_account_counts_once() {
        // `/Alice`, `/%41lice` and the template with the user name `Alice`
        // decode to one account: one key, one quota.
        let spellings = [
            ("s1", "https://dav.puter.com/Alice", "-token"),
            ("s2", "https://dav.puter.com/%41lice", "-token"),
            ("s3", "https://dav.puter.com/{username}", "Alice"),
        ];
        let profiles: Vec<_> = spellings
            .iter()
            .map(|(id, host, user)| {
                p(
                    id,
                    "webdav",
                    Some("puter-webdav"),
                    host,
                    443,
                    user,
                    Some(1_000),
                    Some(25_000_000),
                )
            })
            .collect();
        for profile in &profiles {
            assert_eq!(dedup_key(profile), "webdav:puter-webdav:alice");
        }
        let summary = aggregate(&profiles);
        assert_eq!(summary.unique_count, 1);
        assert_eq!(summary.total_used, 1_000);
    }

    #[test]
    fn a_percent_encoded_puter_account_keys_like_its_user_name() {
        // The connect writes `a@b` into the URL as `a%40b` when it fills the
        // template; a profile saved with that URL and one saved with the
        // template plus the user name `a@b` are the same drive.
        let encoded = p(
            "e1",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com/a%40b",
            443,
            "-token",
            None,
            None,
        );
        let template = p(
            "e2",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com/{username}",
            443,
            "a@b",
            None,
            None,
        );
        assert_eq!(dedup_key(&encoded), "webdav:puter-webdav:a@b");
        assert_eq!(dedup_key(&encoded), dedup_key(&template));
    }

    #[test]
    fn the_unchanged_puter_default_url_keys_by_the_user_name() {
        // The form saves `https://dav.puter.com/{username}` unchanged, so
        // the placeholder must not become the account of every profile.
        let template = "https://dav.puter.com/{username}";
        let puter = |id: &'static str, host: &'static str, user: &'static str, used| {
            p(
                id,
                "webdav",
                Some("puter-webdav"),
                host,
                443,
                user,
                Some(used),
                Some(25_000_000),
            )
        };
        let profiles = [
            puter("t1", template, "alice", 1_000_000),
            puter("t2", template, "bob", 2_000_000),
        ];
        assert_eq!(dedup_key(&profiles[0]), "webdav:puter-webdav:alice");
        assert_eq!(dedup_key(&profiles[1]), "webdav:puter-webdav:bob");
        let summary = aggregate(&profiles);
        assert_eq!(summary.unique_count, 2);
        assert_eq!(summary.total_used, 3_000_000);
        // The same account written with the expanded URL is the same drive.
        let expanded = puter("t3", "https://dav.puter.com/alice", "alice", 0);
        assert_eq!(dedup_key(&expanded), dedup_key(&profiles[0]));
        // The percent-encoded spelling of the placeholder is the same case.
        let encoded = puter("t4", "https://dav.puter.com/%7Busername%7D", "alice", 0);
        assert_eq!(dedup_key(&encoded), dedup_key(&profiles[0]));
        // Under token auth the placeholder resolves to `-token`, which names
        // no account: each profile keeps its own id.
        let token = puter("t5", template, "-token", 0);
        assert_eq!(dedup_key(&token), "id:t5");
    }

    #[test]
    fn a_puter_token_profile_with_no_account_path_never_dedups() {
        // Without the account in the URL two `-token` profiles are
        // indistinguishable, so each falls back to its own id.
        let a = p(
            "p3",
            "webdav",
            Some("puter-webdav"),
            "dav.puter.com",
            443,
            "-token",
            None,
            None,
        );
        let b = p(
            "p4",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com",
            443,
            "-token",
            None,
            None,
        );
        assert_eq!(dedup_key(&a), "id:p3");
        assert_eq!(dedup_key(&b), "id:p4");
        // Password auth still keys by the real username even without a path.
        let c = p(
            "p5",
            "webdav",
            Some("puter-webdav"),
            "dav.puter.com",
            443,
            "carol",
            None,
            None,
        );
        assert_eq!(dedup_key(&c), "webdav:puter-webdav:carol");
        // Side by side, the same account with no account path: the password
        // profile keys by its user name, the token profile cannot name the
        // account at all (`-token` is shared by every account), so it keys by
        // its own id. Merging them would need the account path; without it
        // they stay two entries.
        let carol_token_no_path = p(
            "p9",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com",
            443,
            "-token",
            None,
            None,
        );
        assert_eq!(dedup_key(&carol_token_no_path), "id:p9");
        assert_ne!(dedup_key(&carol_token_no_path), dedup_key(&c));
        assert_eq!(
            aggregate(&[c.clone(), carol_token_no_path.clone()]).unique_count,
            2
        );
        // The password profile with no path and the token profile with the
        // account path name the same drive, so they share one key.
        let carol_token = p(
            "p6",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com/carol",
            443,
            "-token",
            None,
            None,
        );
        assert_eq!(dedup_key(&carol_token), dedup_key(&c));
        // An account written only in the query or fragment is no account
        // path: the key falls back as if there were none.
        let query_only = p(
            "p7",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com?next=/carol",
            443,
            "-token",
            None,
            None,
        );
        assert_eq!(dedup_key(&query_only), "id:p7");
        let fragment_only = p(
            "p8",
            "webdav",
            Some("puter-webdav"),
            "https://dav.puter.com#/carol",
            443,
            "dave",
            None,
            None,
        );
        assert_eq!(dedup_key(&fragment_only), "webdav:puter-webdav:dave");
    }

    #[test]
    fn the_default_port_follows_the_scheme_as_the_ts_twin_does() {
        // The table lives once, in the TS twin's test, between two markers.
        let source = include_str!("../../src/utils/storageDedup.test.ts");
        let start = source.find("/* dedup-port-cases:begin */").unwrap();
        let end = source.find("/* dedup-port-cases:end */").unwrap();
        let block = &source[start..end];
        let json = &block[block.find("= [").unwrap() + 2..=block.rfind(']').unwrap()];
        let cases: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        assert!(cases.len() >= 10);
        for c in cases {
            let host = c["host"].as_str().unwrap();
            let port = c["port"].as_u64().unwrap();
            let profile = p(
                "n",
                "webdav",
                Some("nextcloud"),
                host,
                port,
                "alice",
                None,
                None,
            );
            assert_eq!(
                dedup_key(&profile),
                c["key"].as_str().unwrap(),
                "{host} port {port}"
            );
        }
    }

    #[test]
    fn user_hosted_webdav_presets_key_by_host_too() {
        // nextcloud, seafile and infinicloud take the server URL from the
        // user: the same user name on two servers is two drives, while case
        // and the default port do not split one.
        let a = p(
            "n1",
            "webdav",
            Some("nextcloud"),
            "https://Cloud-A.example.com",
            443,
            "alice",
            None,
            None,
        );
        let b = p(
            "n2",
            "webdav",
            Some("nextcloud"),
            "cloud-b.example.com",
            443,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&a), "webdav:nextcloud:cloud-a.example.com:alice");
        assert_eq!(dedup_key(&b), "webdav:nextcloud:cloud-b.example.com:alice");
        let summary = aggregate(&[a.clone(), b.clone()]);
        assert_eq!(summary.unique_count, 2);
        // Same host spelled differently, and the implicit vs explicit 443,
        // are the same drive.
        let c = p(
            "n3",
            "webdav",
            Some("nextcloud"),
            "cloud-a.example.com",
            0,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&c), dedup_key(&a));
        // A non-default port is a different endpoint.
        let d = p(
            "n4",
            "webdav",
            Some("nextcloud"),
            "cloud-a.example.com",
            8443,
            "alice",
            None,
            None,
        );
        assert_eq!(
            dedup_key(&d),
            "webdav:nextcloud:cloud-a.example.com:8443:alice"
        );
        // seafile and infinicloud follow the same rule.
        let s = p(
            "s1",
            "webdav",
            Some("seafile"),
            "https://seafile.example.com",
            443,
            "bob",
            None,
            None,
        );
        assert_eq!(dedup_key(&s), "webdav:seafile:seafile.example.com:bob");
        let i = p(
            "i1",
            "webdav",
            Some("infinicloud"),
            "https://alice-node.teracloud.jp",
            443,
            "alice@example.com",
            None,
            None,
        );
        assert_eq!(
            dedup_key(&i),
            "webdav:infinicloud:alice-node.teracloud.jp:alice@example.com"
        );
        // An embedded `:port` in the host and the port field name the same
        // endpoint: both spellings, and the explicit-443 forms, key alike.
        let embedded = p(
            "n5",
            "webdav",
            Some("nextcloud"),
            "cloud-a.example.com:8443",
            8443,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&embedded), dedup_key(&d));
        let embedded443 = p(
            "n6",
            "webdav",
            Some("nextcloud"),
            "https://cloud-a.example.com:443",
            0,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&embedded443), dedup_key(&a));
    }

    /// A generic Nextcloud profile saved on a hosted preset's domain and the
    /// preset profile an rclone import names after that host are one drive:
    /// one key, one quota in the summary. A lookalike domain keeps its own.
    #[test]
    fn a_generic_nextcloud_profile_on_a_preset_domain_keys_like_the_preset() {
        let view = |id: &'static str, provider: &'static str, host: &'static str| ProfileView {
            id,
            protocol: "webdav",
            provider_id: Some(provider),
            host,
            port: 443,
            username: "alice",
            used: Some(400),
            total: Some(1_000),
            options: None,
        };
        for (preset, generic_host, preset_host) in [
            (
                "murena",
                "https://murena.io",
                "https://murena.io/remote.php/dav/files/alice/",
            ),
            (
                "felicloud",
                "https://cloud.felicloud.com",
                "https://cloud.felicloud.com/remote.php/dav/files/alice/",
            ),
            (
                "tabdigital",
                "https://fie.nl.tab.digital/remote.php/dav/files/alice/",
                "https://fie.nl.tab.digital/remote.php/dav/files/alice/",
            ),
        ] {
            let legacy = view("legacy", "nextcloud", generic_host);
            let imported = view("imported", preset, preset_host);
            assert_eq!(dedup_key(&legacy), dedup_key(&imported), "{preset}");
            let summary = aggregate(&[legacy, imported]);
            assert_eq!(summary.unique_count, 1, "{preset}");
            assert_eq!(summary.total_used, 400, "{preset}");
            assert_eq!(summary.total_total, 1_000, "{preset}");
        }
        // Only the preset's own domain: a lookalike stays a Nextcloud host.
        let lookalike = view("x", "nextcloud", "https://murena.io.evil.example");
        assert_ne!(
            dedup_key(&lookalike),
            dedup_key(&view("m", "murena", "https://murena.io"))
        );
        assert!(dedup_key(&lookalike).starts_with("webdav:nextcloud:"));
    }

    /// tab.digital keeps each account on one regional server: the same
    /// username on `fie.nl.tab.digital` and `fie.de.tab.digital` is two
    /// accounts, two drives whose quotas add up, while a generic Nextcloud
    /// profile on one of those servers stays that server's drive.
    #[test]
    fn one_username_on_two_tabdigital_servers_is_two_drives() {
        let view =
            |id: &'static str, provider: &'static str, host: &'static str, used: u64| ProfileView {
                id,
                protocol: "webdav",
                provider_id: Some(provider),
                host,
                port: 443,
                username: "alice",
                used: Some(used),
                total: Some(1_000),
                options: None,
            };
        let nl = view(
            "nl",
            "tabdigital",
            "https://fie.nl.tab.digital/remote.php/dav/files/alice/",
            400,
        );
        let de = view(
            "de",
            "tabdigital",
            "https://fie.de.tab.digital/remote.php/dav/files/alice/",
            300,
        );
        let nl_generic = view("nl-generic", "nextcloud", "https://fie.nl.tab.digital", 400);
        assert_ne!(dedup_key(&nl), dedup_key(&de));
        assert_eq!(dedup_key(&nl), dedup_key(&nl_generic));
        let summary = aggregate(&[nl, de, nl_generic]);
        assert_eq!(summary.unique_count, 2);
        assert_eq!(summary.total_used, 700);
        assert_eq!(summary.total_total, 2_000);
    }

    #[test]
    fn normalize_host_strips_url_userinfo_so_secrets_never_reach_a_key() {
        assert_eq!(
            normalize_host("https://user:pass@nas.example.com:8080/dav"),
            "nas.example.com:8080"
        );
        assert_eq!(
            normalize_host("user:pass@nas.example.com/dav"),
            "nas.example.com"
        );
    }

    #[test]
    fn normalize_host_strips_the_query_and_fragment_so_secrets_never_reach_a_key() {
        assert_eq!(
            normalize_host("https://cloud.example.com?access_token=SECRET"),
            "cloud.example.com"
        );
        assert_eq!(
            normalize_host("cloud.example.com:8443#SECRET"),
            "cloud.example.com:8443"
        );
        assert_eq!(
            normalize_host("https://cloud.example.com/dav?access_token=SECRET"),
            "cloud.example.com"
        );
        // An `@` inside the query is not userinfo: the host stays.
        assert_eq!(
            normalize_host("https://cloud.example.com?next=a@b.example"),
            "cloud.example.com"
        );
        let with_query = p(
            "q1",
            "webdav",
            Some("nextcloud"),
            "https://cloud.example.com?access_token=SECRET",
            443,
            "alice",
            None,
            None,
        );
        let plain = p(
            "q2",
            "webdav",
            Some("nextcloud"),
            "https://cloud.example.com",
            443,
            "alice",
            None,
            None,
        );
        assert!(!dedup_key(&with_query).contains("secret"));
        assert_eq!(dedup_key(&with_query), dedup_key(&plain));
        // Generic WebDAV: the `webdav-host:` key.
        let dav = p(
            "q5",
            "webdav",
            None,
            "https://dav.example.com/remote?token=SECRET",
            443,
            "alice",
            None,
            None,
        );
        let dav_plain = p(
            "q6",
            "webdav",
            None,
            "https://dav.example.com",
            443,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&dav), "webdav-host:dav.example.com:alice");
        assert_eq!(dedup_key(&dav), dedup_key(&dav_plain));
        // Custom S3: the `s3-host:` key.
        let s3_plain = p(
            "q7",
            "s3",
            None,
            "https://s3.example.com",
            443,
            "AKIAEXAMPLE",
            None,
            None,
        );
        let s3 = p(
            "q3",
            "s3",
            None,
            "https://s3.example.com?X-Amz-Signature=SECRET",
            443,
            "AKIAEXAMPLE",
            None,
            None,
        );
        assert!(dedup_key(&s3).starts_with("s3-host:s3.example.com:"));
        assert!(!dedup_key(&s3).contains("secret"));
        assert_eq!(dedup_key(&s3), dedup_key(&s3_plain));
        // FTP: the `host:` key.
        let ftp_plain = p("q8", "ftp", None, "ftp.example.com", 21, "bob", None, None);
        let ftp = p(
            "q4",
            "ftp",
            None,
            "ftp.example.com#SECRET",
            21,
            "bob",
            None,
            None,
        );
        assert!(dedup_key(&ftp).starts_with("host:"));
        assert!(dedup_key(&ftp).ends_with(":ftp.example.com:21:bob"));
        assert!(!dedup_key(&ftp).contains("secret"));
        assert_eq!(dedup_key(&ftp), dedup_key(&ftp_plain));
    }

    #[test]
    fn a_stored_preset_alias_keys_like_its_preset() {
        // fastly-object-storage, backblaze-b2 and azure-blob are manifest
        // aliases. One account spelled both ways is one drive, and its cached
        // quota counts once.
        for (canonical, alias, host) in [
            (
                "fastly",
                "fastly-object-storage",
                "eu-central-1.object.fastlystorage.app",
            ),
            (
                "backblaze",
                "backblaze-b2",
                "s3.us-west-004.backblazeb2.com",
            ),
            (
                "linode-object-storage",
                "linode",
                "de-fra-1.linodeobjects.com",
            ),
        ] {
            let profiles = [
                ProfileView {
                    id: "one",
                    protocol: "s3",
                    provider_id: Some(canonical),
                    host,
                    port: 443,
                    username: "ALIASEXAMPLEKEY01",
                    used: Some(1_000_000_000),
                    total: Some(5_000_000_000),
                    options: None,
                },
                ProfileView {
                    id: "two",
                    protocol: "s3",
                    provider_id: Some(alias),
                    host,
                    port: 443,
                    username: "ALIASEXAMPLEKEY01",
                    used: Some(1_000_000_000),
                    total: Some(5_000_000_000),
                    options: None,
                },
            ];
            assert_eq!(dedup_key(&profiles[0]), dedup_key(&profiles[1]), "{alias}");
            assert!(dedup_key(&profiles[1]).starts_with(&format!("s3:{canonical}:")));
            let summary = aggregate(&profiles);
            assert_eq!(summary.profiles, 2);
            assert_eq!(summary.unique_count, 1, "{alias}");
            assert_eq!(summary.total_used, 1_000_000_000, "{alias}");
        }
    }

    /// Mirrors the TS `keys a self-hosted S3 server by the address its
    /// connection opens`, over the same cases.
    #[test]
    fn a_self_hosted_s3_server_keys_by_the_address_its_connection_opens() {
        let key_as = |id: &str,
                      provider: Option<&str>,
                      host: &str,
                      port: u64,
                      endpoint: Option<&str>,
                      username: &str| {
            let mut options = serde_json::json!({ "bucket": id });
            if let Some(endpoint) = endpoint {
                options["endpoint"] = endpoint.into();
            }
            dedup_key(&ProfileView {
                id,
                protocol: "s3",
                provider_id: provider,
                host,
                port,
                username,
                used: None,
                total: None,
                options: Some(&options),
            })
        };
        let key = |id: &str, provider, host: &str, port, endpoint| {
            key_as(id, provider, host, port, endpoint, "minioadmin")
        };
        for provider in [None, Some("custom-s3"), Some("minio")] {
            let one = key("a", provider, "", 443, Some("http://one.example.com:9000"));
            // Two servers with one default access key are two storages.
            for other in ["http://two.example.com:9000", "http://one.example.com:9100"] {
                assert_ne!(
                    key("b", provider, "", 443, Some(other)),
                    one,
                    "{provider:?} {other}"
                );
            }
            assert_ne!(
                key("b", provider, "one.example.com", 9100, None),
                key("a", provider, "one.example.com", 9200, None),
                "{provider:?}"
            );
            // One server, however the profile writes it.
            for (host, port, endpoint) in [
                ("one.example.com", 9000, None),
                ("one.example.com:9000", 443, None),
                ("http://One.example.com:9000/", 443, None),
                ("", 9000, Some("one.example.com")),
                ("", 9000, Some("http://one.example.com")),
                ("", 443, Some(" http://one.example.com:9000/ ")),
                // The endpoint is the address used, not the server beside it.
                ("two.example.com", 443, Some("http://one.example.com:9000")),
                ("one.example.com", 9000, Some(" ")),
            ] {
                assert_eq!(
                    key("b", provider, host, port, endpoint),
                    one,
                    "{provider:?} {host} {port} {endpoint:?}"
                );
            }
            // The normal port is not written in the key.
            let plain = key("a", provider, "s3.example.com", 443, None);
            assert_eq!(
                key("b", provider, "", 443, Some("https://s3.example.com:443")),
                plain
            );
            assert!(plain.starts_with("s3-host:s3.example.com:"), "{plain}");
            assert_eq!(plain.matches(':').count(), 2, "{plain}");
            // No address: nothing says that two profiles are one account.
            assert_eq!(key("a", provider, "", 443, None), "id:a", "{provider:?}");
            assert_eq!(key("b", provider, " ", 443, Some(" ")), "id:b");
            // Nor does an address that opens nothing.
            assert_eq!(
                key("a", provider, "", 443, Some("http://one example.com")),
                "id:a"
            );
        }
        // An Amazon S3 profile without an address opens Amazon: two buckets
        // of one access key stay one account.
        let amazon = Some("amazon-s3");
        assert_eq!(
            key("a", amazon, "", 443, None),
            key("b", amazon, "s3.amazonaws.com", 443, None)
        );
        assert_ne!(
            key("a", amazon, "", 443, None),
            key_as("b", amazon, "", 443, None, "KEYEXAMPLE0001")
        );
    }

    /// Mirrors the TS `keys an S3 profile without a preset like the preset its
    /// host belongs to`, over the same host cases.
    #[test]
    fn an_s3_profile_without_a_preset_keys_like_the_preset_of_its_host() {
        let map: serde_json::Value =
            serde_json::from_str(include_str!("../../src/shared/s3-host-map.json")).unwrap();
        let key = |provider: Option<&str>, host: &str, endpoint: Option<&str>, username: &str| {
            let options = endpoint.map(|endpoint| serde_json::json!({ "endpoint": endpoint }));
            dedup_key(&ProfileView {
                id: "p",
                protocol: "s3",
                provider_id: provider,
                host,
                port: 443,
                username,
                used: None,
                total: None,
                options: options.as_ref(),
            })
        };
        let access = "KEYEXAMPLE0001";
        let mut joined = 0;
        for case in map["cases"].as_array().unwrap() {
            let host = case["host"].as_str().unwrap();
            let preset = case["providerId"].as_str();
            for id in [None, Some(""), Some("custom-s3"), Some("amazon-s3")] {
                if !is_s3_preset(preset) {
                    let own = key(id, host, None, access);
                    assert!(own.starts_with("s3-host:"), "{id:?} {host}: {own}");
                    continue;
                }
                joined += 1;
                let expected = key(preset, host, None, access);
                let url = format!("https://{host}:443/");
                for (server, endpoint) in [
                    (host, None),
                    (url.as_str(), None),
                    ("", Some(url.as_str())),
                    // The endpoint is the address used: the host beside it
                    // does not decide.
                    ("s3.example.com", Some(host)),
                    (host, Some(" ")),
                ] {
                    assert_eq!(
                        key(id, server, endpoint, access),
                        expected,
                        "{id:?} {server} {endpoint:?}"
                    );
                }
                // Telnyx is read from either address, to keep its key out.
                if preset != Some("telnyx") {
                    let other = key(id, host, Some("https://s3.example.com"), access);
                    assert!(other.starts_with("s3-host:"), "{id:?} {host}: {other}");
                }
            }
        }
        assert!(joined > 100, "{joined}");
        // Two access keys are two accounts, and without one nothing says the
        // account is the same.
        let custom = Some("custom-s3");
        let frankfurt = "de-fra-1.linodeobjects.com";
        assert_ne!(
            key(custom, frankfurt, None, "KEYEXAMPLE0002"),
            key(custom, frankfurt, None, access)
        );
        assert_ne!(
            key(custom, frankfurt, None, " "),
            key(custom, "us-ord-1.linodeobjects.com", None, " ")
        );
    }

    /// The cases of `never names the access key of an S3 profile` in
    /// src/utils/storageDedup.test.ts.
    #[test]
    fn a_key_never_names_the_access_key_of_an_s3_profile() {
        for (provider, host) in [
            (Some("yandex-storage"), "storage.yandexcloud.net"),
            (Some("custom-s3"), "storage.yandexcloud.net"),
            (Some("custom-s3"), "de-fra-1.linodeobjects.com"),
            (Some("dosya-s3"), "api.dosya.dev"),
            (None, "s3.example.com"),
        ] {
            let key = dedup_key(&ProfileView {
                id: "a",
                protocol: "s3",
                provider_id: provider,
                host,
                port: 443,
                username: "keyexample01",
                used: None,
                total: None,
                options: None,
            });
            assert!(key.starts_with("s3"), "{provider:?} {host}: {key}");
            assert!(!key.contains("keyexample01"), "{provider:?} {host}: {key}");
        }
    }

    #[test]
    fn a_custom_s3_profile_and_an_import_of_one_akamai_account_count_once() {
        let options = serde_json::json!({ "endpoint": "https://de-fra-1.linodeobjects.com" });
        let quota = |id, provider, host, options| ProfileView {
            id,
            protocol: "s3",
            provider_id: Some(provider),
            host,
            port: 443,
            username: "KEYEXAMPLE0001",
            used: Some(1_000_000_000),
            total: Some(5_000_000_000),
            options,
        };
        let summary = aggregate(&[
            quota("custom", "custom-s3", "", Some(&options)),
            quota(
                "import",
                "linode-object-storage",
                "de-fra-1.linodeobjects.com",
                None,
            ),
        ]);
        assert_eq!(summary.unique_count, 1);
        assert_eq!(summary.total_total, 5_000_000_000);
    }

    #[test]
    fn case6_quota_summed_once_per_dedup_key() {
        // Three Wasabi profiles, same access key -> 1 unique drive.
        let profiles: Vec<ProfileView> = (0..3)
            .map(|i| ProfileView {
                id: ["a", "b", "c"][i],
                protocol: "s3",
                provider_id: Some("wasabi"),
                host: "s3.wasabisys.com",
                port: 443,
                username: "AKIA_SAME_KEY_HERE_X",
                used: Some(1_000_000_000),
                total: Some(10_000_000_000),
                options: None,
            })
            .collect();
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 3);
        assert_eq!(summary.unique_count, 1);
        // 1 GB, NOT 3 GB: the whole point of Phase 4.
        assert_eq!(summary.total_used, 1_000_000_000);
        assert_eq!(summary.total_total, 10_000_000_000);
    }

    #[test]
    fn opaque_token_username_falls_back_to_id_no_false_dedup() {
        // Two Drime profiles with very long opaque tokens as username -> two
        // separate dedup keys (no false dedup).
        let profiles = [
            p(
                "d1",
                "drime",
                Some("drime"),
                "",
                0,
                "thisisaverylongopaquetokenstringwithoutemailorspacesabc",
                Some(0),
                Some(20_000_000_000),
            ),
            p(
                "d2",
                "drime",
                Some("drime"),
                "",
                0,
                "thisisaverylongopaquetokenstringwithoutemailorspacesabc",
                Some(0),
                Some(20_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.profiles, 2);
        assert_eq!(summary.unique_count, 2); // distinct id:<profileId>
    }

    #[test]
    fn divergent_quotas_use_max_not_sum() {
        // Two duplicate profiles whose quota readings disagree (one was
        // refreshed before the user uploaded a big file). Conservative `max`
        // wins: never sum.
        let profiles = [
            p(
                "p1",
                "s3",
                Some("wasabi"),
                "s3.wasabisys.com",
                443,
                "AKIA_SAME",
                Some(40_000_000_000),
                Some(1_000_000_000_000),
            ),
            p(
                "p2",
                "s3",
                Some("wasabi"),
                "s3.wasabisys.com",
                443,
                "AKIA_SAME",
                Some(50_000_000_000),
                Some(1_000_000_000_000),
            ),
        ];
        let summary = aggregate(&profiles);
        assert_eq!(summary.unique_count, 1);
        assert_eq!(summary.total_used, 50_000_000_000);
    }

    #[test]
    fn normalize_host_strips_scheme_path_and_www() {
        assert_eq!(
            normalize_host("https://Www.Example.com/dav/"),
            "example.com"
        );
        assert_eq!(
            normalize_host("webdavs://nas.local:8080/share"),
            "nas.local:8080"
        );
    }

    #[test]
    fn classify_covers_all_provider_categories() {
        assert_eq!(classify("googledrive"), ProtocolClass::OAuth);
        assert_eq!(classify("filen"), ProtocolClass::E2e);
        assert_eq!(classify("webdav"), ProtocolClass::WebDav);
        assert_eq!(classify("s3"), ProtocolClass::S3);
        assert_eq!(classify("azure"), ProtocolClass::Azure);
        assert_eq!(classify("ftp"), ProtocolClass::Ftp);
        assert_eq!(classify("ftps"), ProtocolClass::Ftps);
        assert_eq!(classify("sftp"), ProtocolClass::Sftp);
        assert_eq!(classify("aerocloud"), ProtocolClass::AeroCloud);
        assert_eq!(classify("koofr"), ProtocolClass::Api);
        assert_eq!(classify("github"), ProtocolClass::Api);
    }

    #[test]
    fn lifetimecloud_webdav_dedup_keys_match_contract() {
        assert!(is_webdav_preset(Some("lifetimecloud")));

        let alice_tmpl = p(
            "lc-alice-tmpl",
            "webdav",
            Some("lifetimecloud"),
            "https://lifetimecloud.me/dav/{username}/",
            443,
            "alice",
            Some(100),
            Some(1_000),
        );
        let alice_exp = p(
            "lc-alice-exp",
            "webdav",
            Some("lifetimecloud"),
            "https://lifetimecloud.me/dav/alice/",
            443,
            "alice",
            Some(200),
            Some(1_000),
        );
        let bob_tmpl = p(
            "lc-bob-tmpl",
            "webdav",
            Some("lifetimecloud"),
            "https://lifetimecloud.me/dav/{username}/",
            443,
            "bob",
            Some(50),
            Some(1_000),
        );
        let tok_user = "deadbeef".repeat(8);
        let tok_a = p(
            "lc-tok-a",
            "webdav",
            Some("lifetimecloud"),
            "https://lifetimecloud.me/dav/{username}/",
            443,
            &tok_user,
            None,
            None,
        );
        let tok_b = p(
            "lc-tok-b",
            "webdav",
            Some("lifetimecloud"),
            "https://lifetimecloud.me/dav/{username}/",
            443,
            &tok_user,
            None,
            None,
        );

        assert_eq!(dedup_key(&alice_tmpl), "webdav:lifetimecloud:alice");
        assert_eq!(dedup_key(&alice_exp), "webdav:lifetimecloud:alice");
        assert_eq!(dedup_key(&bob_tmpl), "webdav:lifetimecloud:bob");
        assert_eq!(dedup_key(&tok_a), "webdav:lifetimecloud:id:lc-tok-a");
        assert_eq!(dedup_key(&tok_b), "webdav:lifetimecloud:id:lc-tok-b");
        assert_eq!(
            aggregate(&[alice_tmpl, alice_exp, bob_tmpl]).unique_count,
            2
        );
    }

    /// One table with the TS `getStorageDedupKey`
    /// (`src/shared/hosted-nextcloud-dedup-cases.json`): a hosted Nextcloud
    /// account keys once whatever URL, port or query the profile wrote, and a
    /// self-hosted one keeps its host and effective port.
    /// The host a key names is the host the connection reaches: for each of
    /// these spellings `normalize_host` gives the host a URL parser (the `url`
    /// crate, which the HTTP client uses) reads, `www.` and the port aside.
    #[test]
    fn the_key_host_is_the_host_the_connection_reaches() {
        for raw in [
            "https://murena.io/?next=a@b.example",
            "https://evil.example\\@murena.io/",
            "https://evil.example\\@murena.io",
            "https://murena.io@evil.example/",
            "https://user:pw@murena.io/",
            "https://evil.example#@murena.io",
            "https://evil.example?@murena.io",
            "https://evil.example;@murena.io/",
            "https://murena.io.evil.example/",
            "https://evil.example/@murena.io",
            "https://murena.io\\remote.php\\dav",
            "https://Cloud.Example.com:8443/remote.php/dav/files/alice/",
        ] {
            let parsed = url::Url::parse(raw).unwrap();
            let expected = parsed.host_str().unwrap();
            let key_host = normalize_host(raw);
            let key_host = key_host.split(':').next().unwrap();
            assert_eq!(key_host, expected.trim_start_matches("www."), "{raw}");
        }
    }

    /// `aerocloud_webdav_port` passes the profile port as a `u16`
    /// (`u16::try_from(field_port).ok()` in `direct_provider_config`): a port
    /// field over 65535 never reaches `WebDavConfig` and falls back to the
    /// scheme's default. Held equal to the TS `aeroCloudWebDavPort`.
    /// The port field `80` on an `https` (or `webdavs`/`davs`) URL with no
    /// port in its authority is a leftover default, omitted as `443` on an
    /// `http` URL is: the key is the default 443 key. A `:80` written in the
    /// URL authority still wins and keys on port 80.
    #[test]
    fn an_https_url_with_a_leftover_port_80_keys_on_the_default_port() {
        let key = |host: &str, port: u64| {
            dedup_key(&p(
                "h",
                "webdav",
                Some("nextcloud"),
                host,
                port,
                "alice",
                None,
                None,
            ))
        };
        assert_eq!(
            key("https://nas.example", 80),
            "webdav:nextcloud:nas.example:alice"
        );
        assert_eq!(
            key("https://nas.example", 80),
            key("https://nas.example", 443)
        );
        assert_eq!(
            key("webdavs://nas.example", 80),
            key("https://nas.example", 443)
        );
        assert_eq!(
            key("davs://nas.example", 80),
            key("https://nas.example", 443)
        );
        assert_eq!(
            key("https://nas.example:80", 80),
            "webdav:nextcloud:nas.example:80:alice"
        );
    }

    #[test]
    fn aerocloud_webdav_port_falls_back_for_a_field_port_over_u16() {
        let extra = SurfaceExtra::new();
        assert_eq!(
            aerocloud_webdav_port("https://nas.home", 65536, "alice", &extra),
            Some(443)
        );
        assert_eq!(
            aerocloud_webdav_port("https://nas.home", 70000, "alice", &extra),
            Some(443)
        );
        assert_eq!(
            aerocloud_webdav_port("https://nas.home", 8443, "alice", &extra),
            Some(8443)
        );
    }

    /// A WebDAV profile with no preset keys with the host and the port the
    /// connection opens (`effective_webdav_endpoint`), 443 left out as for
    /// the user-hosted presets: the key held the host alone, so `nas.home` on
    /// 5006 and on 443, two servers, were one drive. The rows are the shared
    /// table both twins read (`dedup-generic-webdav-cases` in
    /// `storageDedup.test.ts`).
    #[test]
    fn a_generic_webdav_key_carries_the_port_the_connection_opens() {
        let ts = include_str!("../../src/utils/storageDedup.test.ts");
        let block = &ts[ts.find("/* dedup-generic-webdav-cases:begin */").unwrap()
            ..ts.find("/* dedup-generic-webdav-cases:end */").unwrap()];
        let cases: Vec<serde_json::Value> = serde_json::from_str(
            &block[block.find("= [").unwrap() + 2..=block.rfind(']').unwrap()],
        )
        .unwrap();
        assert!(cases.len() >= 8, "{}", cases.len());
        for case in &cases {
            let host = case["host"].as_str().unwrap();
            let port = case["port"].as_u64().unwrap();
            let view = p("g", "webdav", None, host, port, "alice", None, None);
            assert_eq!(
                dedup_key(&view),
                case["key"].as_str().unwrap(),
                "{host} port {port}"
            );
        }
        let other = p("a", "webdav", None, "nas.home", 5006, "alice", None, None);
        let standard = p("b", "webdav", None, "nas.home", 443, "alice", None, None);
        assert_ne!(dedup_key(&other), dedup_key(&standard));
        // Every surface opens the port written after the path, 5006
        // (`read_server_field`): the drive on 5006, not the one on 443.
        let path_port = p(
            "c",
            "webdav",
            None,
            "nas.home/dav:5006",
            443,
            "alice",
            None,
            None,
        );
        assert_eq!(dedup_key(&path_port), dedup_key(&other));
        assert_ne!(dedup_key(&path_port), dedup_key(&standard));
    }

    /// A WebDAV host without a scheme that writes its port at the end of its
    /// path (`h.test/dav:123`, the form CloudPanel saves) keys with that port,
    /// the one every surface connects to (`util::endpoint::read_server_field`
    /// since #1712): keyed with 443 alone it was one drive with `h.test:443`
    /// and the quota of two servers was merged. The rows are the shared table both twins read
    /// (`dedup-path-port-cases` in `storageDedup.test.ts`).
    #[test]
    fn a_port_written_at_the_end_of_the_path_is_the_key_port() {
        let ts = include_str!("../../src/utils/storageDedup.test.ts");
        let block = &ts[ts.find("/* dedup-path-port-cases:begin */").unwrap()
            ..ts.find("/* dedup-path-port-cases:end */").unwrap()];
        let cases: Vec<serde_json::Value> = serde_json::from_str(
            &block[block.find("= [").unwrap() + 2..=block.rfind(']').unwrap()],
        )
        .unwrap();
        assert!(cases.len() >= 9, "{}", cases.len());
        for case in &cases {
            let host = case["host"].as_str().unwrap();
            let port = case["port"].as_u64().unwrap();
            let view = p(
                "n",
                "webdav",
                Some("nextcloud"),
                host,
                port,
                "alice",
                None,
                None,
            );
            assert_eq!(
                dedup_key(&view),
                case["key"].as_str().unwrap(),
                "{host} port {port}"
            );
        }
        // The defect itself: two servers, two drives.
        let path_port = p(
            "a",
            "webdav",
            Some("nextcloud"),
            "h.test/dav:123",
            443,
            "alice",
            None,
            None,
        );
        let default_port = p(
            "b",
            "webdav",
            Some("nextcloud"),
            "h.test:443",
            443,
            "alice",
            None,
            None,
        );
        assert_ne!(dedup_key(&path_port), dedup_key(&default_port));
    }

    /// The port each surface opens for a WebDAV profile of `alice` on main,
    /// read from the connects' own builders, `None` where one builds no URL:
    /// AeroCloud (`server_field_with_port`, `parse_server_field_for`,
    /// `profile_connection_extra`, `WebDavConfig`), the GUI from My Servers
    /// (the field whole into `ProviderConnectionParams::to_provider_config`,
    /// then `WebDavConfig`), the GUI form (`split_inline_host_port` first),
    /// MCP and the CLI (`profile_connection_extra` on the whole field, then
    /// `WebDavConfig`, as `mcp::pool` builds it).
    fn ports_the_surfaces_open(host: &str, field_port: u64) -> [Option<u64>; 4] {
        ports_the_surfaces_open_for(host, field_port, "alice")
    }

    /// `ports_the_surfaces_open` for a profile of `user`.
    fn ports_the_surfaces_open_for(host: &str, field_port: u64, user: &str) -> [Option<u64>; 4] {
        ports_the_surfaces_open_with(host, field_port, user, None, &serde_json::json!({}))
    }

    /// `ports_the_surfaces_open_for` for a profile of a preset and saved
    /// options: AeroCloud and MCP/CLI build their `extra` (the scheme
    /// included) in `profile_connection_extra`, the GUI sends the saved scheme
    /// as `tls_mode` (`connectTlsMode` in `src/utils/profileSecurity.ts`).
    fn ports_the_surfaces_open_with(
        host: &str,
        field_port: u64,
        user: &str,
        provider_id: Option<&str>,
        options: &serde_json::Value,
    ) -> [Option<u64>; 4] {
        let reached = |config: &crate::providers::ProviderConfig| -> Option<u64> {
            let url = crate::providers::WebDavConfig::from_provider_config(config)
                .ok()?
                .url;
            url::Url::parse(&url)
                .ok()?
                .port_or_known_default()
                .map(u64::from)
        };
        let config =
            |host: String, port: Option<u16>, extra: std::collections::HashMap<String, String>| {
                crate::providers::ProviderConfig {
                    name: "n".to_string(),
                    provider_type: crate::providers::ProviderType::WebDav,
                    host,
                    port,
                    username: (!user.is_empty()).then(|| user.to_string()),
                    password: Some("p".to_string()),
                    initial_path: None,
                    extra,
                }
            };
        let profile = serde_json::json!({
            "protocol": "webdav",
            "providerId": provider_id,
            "host": host,
            "port": field_port,
            "username": user,
            "options": options,
        });
        let webdav = crate::providers::ProviderType::WebDav;

        // AeroCloud (`direct_provider_config`): the port field written into
        // the field, the field split as every reader splits it; with no job
        // port the split port or the profile's port field is the one opened
        // (`options.port` is not read).
        let server = crate::cloud_provider_factory::server_field_with_port(
            host,
            (field_port != 0).then_some(field_port),
        );
        let (split_host, split_port) =
            crate::cloud_provider_factory::parse_server_field_for(webdav, &server);
        let (aerocloud_extra, aerocloud_host) =
            crate::profile_loader::profile_connection_extra(&profile, webdav, &split_host);
        let aero_port = split_port.or_else(|| u16::try_from(field_port).ok());
        let aerocloud = reached(&config(aerocloud_host, aero_port, aerocloud_extra));
        let gui_tls = options
            .as_object()
            .and_then(crate::profile_security::gui_webdav_scheme);

        let gui = |server: &str, port: u64| {
            serde_json::from_value::<crate::provider_commands::ProviderConnectionParams>(
                serde_json::json!({
                    "protocol": "webdav",
                    "server": server,
                    "port": port,
                    "username": user,
                    "password": "p",
                    "provider_id": provider_id,
                    "tls_mode": gui_tls,
                }),
            )
            .ok()
            .and_then(|params| params.to_provider_config().ok())
            .and_then(|config| reached(&config))
        };
        let gui_saved = gui(host, field_port);
        let (server, port) = split_inline_host_port(host)
            .map(|(host, port)| (host, u64::from(port)))
            .unwrap_or((host, field_port));
        let gui_form = gui(server, port);

        let (cli_extra, cli_host) =
            crate::profile_loader::profile_connection_extra(&profile, webdav, host);
        // `aeroftp_cli` reads the port field `as u16`, MCP's pool
        // `unwrap_or(0) as u16`: cut to 16 bits, 0 being the default.
        let cli = {
            let port = field_port as u16;
            reached(&config(cli_host, (port > 0).then_some(port), cli_extra))
        };
        [aerocloud, gui_saved, gui_form, cli]
    }

    /// The ports a key holds for the ports the surfaces open: one when every
    /// surface that builds a URL opens the same, else each surface's in the
    /// fixed order; `None` when no surface builds one.
    fn key_ports(surfaces: [Option<u64>; 4]) -> Option<Vec<Option<u64>>> {
        let mut opened: Vec<u64> = surfaces.into_iter().flatten().collect();
        opened.sort_unstable();
        opened.dedup();
        match opened.as_slice() {
            [] => None,
            [port] => Some(vec![Some(*port)]),
            _ => Some(surfaces.to_vec()),
        }
    }

    /// A `{username}` placeholder is filled on every connect, so a template
    /// keys as what it opens for the profile's user name, and a name the
    /// connect refuses builds no URL on any surface: the key holds the ports
    /// the real builders open for that user, for every row of the shared
    /// table, which both twins read.
    #[test]
    fn a_username_template_keys_as_what_the_connect_opens() {
        let rows = shared_table("dedup-username-template-cases");
        let (mut opened, mut refused) = (0, 0);
        for case in &rows {
            let host = case["host"].as_str().unwrap();
            let port = case["port"].as_u64().unwrap();
            let user = case["username"].as_str().unwrap();
            let view = p("u", "webdav", None, host, port, user, None, None);
            assert_eq!(
                dedup_key(&view),
                case["key"].as_str().unwrap(),
                "{host} port {port} user {user:?}"
            );
            match key_ports(ports_the_surfaces_open_for(host, port, user)) {
                Some(ports) => {
                    assert_eq!(effective_webdav_endpoint(&view).1, ports, "{user:?}");
                    opened += 1;
                }
                None => refused += 1,
            }
        }
        assert!(opened >= 5 && refused >= 10, "{opened} {refused}");
        // A user name the host can take keys as the host it names.
        let mut literal_rows = 0;
        for case in &rows {
            let host = case["host"].as_str().unwrap();
            let port = case["port"].as_u64().unwrap();
            let user = case["username"].as_str().unwrap();
            let authority = host.split('/').nth(2).unwrap_or("");
            let Ok(literal) = crate::connection_manifest::expand_username_in_url(host, user) else {
                continue;
            };
            if !authority.contains("{username}") {
                continue;
            }
            assert_eq!(
                dedup_key(&p("u", "webdav", None, host, port, user, None, None)),
                dedup_key(&p("l", "webdav", None, &literal, port, user, None, None)),
                "{host} as its literal host"
            );
            literal_rows += 1;
        }
        assert!(literal_rows >= 2, "{literal_rows}");
    }

    #[test]
    fn the_webdav_scheme_moves_the_port_as_each_surface_reads_it() {
        let rows = shared_table("dedup-webdav-scheme-cases");
        let mut moved = 0;
        for case in &rows {
            let host = case["host"].as_str().unwrap();
            let port = case["port"].as_u64().unwrap();
            let provider_id = case["providerId"].as_str();
            let options = &case["options"];
            let view = ProfileView {
                options: Some(options),
                ..p("s", "webdav", provider_id, host, port, "alice", None, None)
            };
            assert_eq!(
                dedup_key(&view),
                case["key"].as_str().unwrap(),
                "{host} port {port} {options}"
            );
            let surfaces = ports_the_surfaces_open_with(host, port, "alice", provider_id, options);
            if let Some(ports) = key_ports(surfaces) {
                assert_eq!(
                    effective_webdav_endpoint(&view).1,
                    ports,
                    "{host} {port} {options}"
                );
            }
            if surfaces.contains(&Some(80)) {
                moved += 1;
            }
        }
        assert!(moved >= 8, "{moved}");
        let key = |port: u64, options: serde_json::Value| {
            let view = p(
                "s",
                "webdav",
                None,
                "nas.home/dav?next=https://other.example",
                port,
                "alice",
                None,
                None,
            );
            dedup_key(&ProfileView {
                options: Some(&options),
                ..view
            })
        };
        // `http` on 8443 opens 80, `auto` on 443 opens 443: two servers.
        assert_ne!(
            key(8443, serde_json::json!({"webdavScheme": "http"})),
            key(443, serde_json::json!({}))
        );
        // On `http` the URL opens 80 whatever the port field: one server.
        assert_eq!(
            key(8443, serde_json::json!({"webdavScheme": "http"})),
            key(443, serde_json::json!({"webdavScheme": "http"}))
        );
    }

    /// The key of a row of a shared table that carries its own protocol,
    /// user name, preset and options.
    fn row_key(case: &serde_json::Value) -> String {
        let view = p(
            "t",
            case["protocol"].as_str().unwrap(),
            case["providerId"].as_str(),
            case["host"].as_str().unwrap(),
            case["port"].as_u64().unwrap(),
            case["username"].as_str().unwrap(),
            None,
            None,
        );
        dedup_key(&ProfileView {
            options: case.get("options"),
            ..view
        })
    }

    #[test]
    fn the_keys_read_text_as_rust_reads_it() {
        let rows = shared_table("dedup-text-normalization-cases");
        let keys: Vec<String> = rows.iter().map(row_key).collect();
        for (case, key) in rows.iter().zip(&keys) {
            assert_eq!(key, case["key"].as_str().unwrap(), "{case}");
        }
        // WebDAV keeps `www.`; a template naming it keys as the literal host.
        assert_ne!(keys[0], keys[1]);
        assert_eq!(keys[2], keys[3]);
        assert_ne!(keys[5], keys[6]);
        // A hosted preset and every other protocol still drop it.
        assert_eq!(keys[7], keys[8]);
        assert_eq!(keys[9], keys[10]);
        // ASCII lowercasing: `É` is not `é`.
        assert_ne!(keys[15], keys[16]);
        assert_ne!(keys[17], keys[18]);
    }

    #[test]
    fn a_hosted_template_keys_as_its_literal_host() {
        let rows = shared_table("dedup-hosted-template-cases");
        let keys: Vec<String> = rows.iter().map(row_key).collect();
        for (case, key) in rows.iter().zip(&keys) {
            assert_eq!(key, case["key"].as_str().unwrap(), "{case}");
        }
        assert_eq!(keys[0], keys[1]);
        assert_eq!(keys[2], keys[3]);
        assert_eq!(keys[4], keys[5]);
        assert!(keys[0].starts_with("webdav:murena:"), "{}", keys[0]);
        assert!(keys[2].starts_with("webdav:felicloud:"), "{}", keys[2]);
        assert!(keys[4].starts_with("webdav:tabdigital:"), "{}", keys[4]);
        // The preset's domain written by the user name itself.
        assert_eq!(keys[7], keys[8]);
        assert_eq!(keys[9], keys[10]);
        assert_eq!(keys[11], keys[12]);
        assert!(keys[7].starts_with("webdav:murena:"), "{}", keys[7]);
        assert!(keys[9].starts_with("webdav:felicloud:"), "{}", keys[9]);
        assert!(keys[11].starts_with("webdav:tabdigital:"), "{}", keys[11]);
    }

    #[test]
    fn round_5_pairs_field_port_user_name_and_a_scheme_in_a_query() {
        let key = |host: &str, port: u64, user: &str| {
            dedup_key(&p("r", "webdav", None, host, port, user, None, None))
        };
        // A port field over 65535 is no port for the GUI (a `u16` there) and
        // is cut to 16 bits by MCP and the CLI; every surface that builds a
        // URL opens the port the URL writes: not the 443 drive.
        assert_eq!(
            ports_the_surfaces_open("https://nas.home:8443", 65536),
            [Some(8443), None, None, Some(8443)]
        );
        assert_ne!(
            key("https://nas.home:8443", 65536, "alice"),
            key("https://nas.home", 443, "alice")
        );
        assert_eq!(
            key("https://nas.home:8443", 65536, "alice"),
            "webdav-host:nas.home:8443:alice"
        );
        // A `:` in the user name never reads as a port, and a `%3A` written in
        // the name is not the `:` the key writes so.
        assert_ne!(
            key("nas.home", 443, "8443:alice"),
            key("nas.home", 8443, "alice")
        );
        assert_ne!(
            key("nas.home", 443, "8443%3Aalice"),
            key("nas.home", 443, "8443:alice")
        );
        // A `://` in a query is no scheme: the URL opens 443 for both field ports.
        assert_eq!(
            key("nas.home/dav?next=https://other.example", 8443, "alice"),
            key("nas.home/dav?next=https://other.example", 443, "alice")
        );
    }

    /// The rows of a shared table in `storageDedup.test.ts`.
    fn shared_table(name: &str) -> Vec<serde_json::Value> {
        let ts = include_str!("../../src/utils/storageDedup.test.ts");
        let block = &ts[ts.find(&format!("/* {name}:begin */")).unwrap()
            ..ts.find(&format!("/* {name}:end */")).unwrap()];
        serde_json::from_str(&block[block.find("= [").unwrap() + 2..=block.rfind(']').unwrap()])
            .unwrap()
    }

    /// The ports of the key are the ports the surfaces open
    /// (`ports_the_surfaces_open`) for every row of the shared tables and of
    /// the hosted Nextcloud cases: one when every surface that builds a URL
    /// opens the same, else each surface's in the fixed order, none when every
    /// surface opens 443 (`webdav_port_label`). A scheme the connect does not
    /// know, or a row no surface builds a URL for, is left out: the key falls
    /// back to the port written.
    #[test]
    fn the_key_ports_are_the_ports_every_surface_opens() {
        let hosted: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/hosted-nextcloud-dedup-cases.json"
        ))
        .unwrap();
        let rows: Vec<serde_json::Value> = [
            "dedup-port-cases",
            "dedup-path-port-cases",
            "dedup-generic-webdav-cases",
        ]
        .iter()
        .flat_map(|name| shared_table(name))
        .chain(hosted["cases"].as_array().unwrap().iter().cloned())
        .collect();
        let (mut checked, mut apart) = (0, 0);
        for case in &rows {
            let host = case["host"].as_str().unwrap();
            let field_port = case["port"].as_u64().unwrap();
            if host.contains("://") && webdav_scheme_port(host).is_none() {
                continue;
            }
            let Some(expected) = key_ports(ports_the_surfaces_open(host, field_port)) else {
                continue;
            };
            let view = p(
                "n",
                "webdav",
                Some("nextcloud"),
                host,
                field_port,
                "alice",
                None,
                None,
            );
            assert_eq!(
                effective_webdav_endpoint(&view).1,
                expected,
                "{host} port {field_port}"
            );
            checked += 1;
            apart += usize::from(expected.len() > 1);
        }
        // Since #1712 every reader reads the field by one rule
        // (`util::endpoint::read_server_field`), so the surfaces agree; the
        // GUI connect form still splits a bare `host:port` first
        // (`h.test?v=a:123` on 8443 opens 123 there), so one row stays apart.
        assert!(checked >= 60 && apart >= 1, "{checked} {apart}");
        assert_eq!(webdav_port_label(&[Some(443)]), None);
        assert_eq!(webdav_port_label(&[Some(8443)]).as_deref(), Some("8443"));
        assert_eq!(
            webdav_port_label(&[Some(8443), Some(443), None, Some(8443)]).as_deref(),
            Some("8443~443~-~8443")
        );
    }

    /// A hosted Nextcloud key reads the port written in its field as every
    /// surface opens it (`read_server_field`, since #1712): `/dav:443` on the
    /// port field 8443 opens 443 everywhere, so it is the 443 drive.
    /// Held equal to the TS test of the same name.
    #[test]
    fn a_hosted_nextcloud_key_reads_the_port_written_in_its_field() {
        let key = |pid: &str, host: &str, port: u64| {
            dedup_key(&p(
                "f",
                "webdav",
                Some(pid),
                host,
                port,
                "alice",
                None,
                None,
            ))
        };
        assert_eq!(
            key("felicloud", "cloud.felicloud.com/dav:443", 8443),
            "webdav:felicloud:alice"
        );
        assert_eq!(
            key("felicloud", "cloud.felicloud.com/dav:443", 443),
            "webdav:felicloud:alice"
        );
        assert_eq!(
            key("tabdigital", "fie.nl.tab.digital/dav:443", 8443),
            "webdav:tabdigital:fie.nl.tab.digital:alice"
        );
        assert_ne!(
            key("tabdigital", "fie.nl.tab.digital/dav:8443", 443),
            key("tabdigital", "fie.nl.tab.digital/dav:443", 443)
        );
    }

    /// The pairs of CodeRabbit's reviews on #1718. Before #1712 each pair
    /// was two servers on one surface; since #1712 every reader reads the
    /// field by one rule (`util::endpoint::read_server_field`), so each pair
    /// opens one port on every surface and is one drive. Two profiles share
    /// a key exactly when every surface opens them on the same port: the
    /// last pairs still differ on a surface and keep two keys.
    #[test]
    fn profiles_share_a_key_exactly_when_every_surface_opens_one_port() {
        let key = |host: &str, port: u64| {
            dedup_key(&p(
                "n",
                "webdav",
                Some("nextcloud"),
                host,
                port,
                "alice",
                None,
                None,
            ))
        };
        // (host, port field, [AeroCloud, GUI from My Servers, GUI form, MCP and CLI])
        type Profile = (&'static str, u64, [u64; 4]);
        let pairs: [(Profile, Profile, bool); 8] = [
            // A trailing space: trimmed, the written port is read.
            (
                (" h.test/dav:123 ", 443, [123; 4]),
                ("h.test", 123, [123; 4]),
                true,
            ),
            // A `:digits` in a query is part of the query.
            (
                ("h.test/dav?v=a:123", 8443, [8443; 4]),
                ("h.test/dav:8443", 443, [8443; 4]),
                true,
            ),
            // The port written after the path wins over the port field.
            (
                ("h.test/dav:123", 8443, [123; 4]),
                ("h.test", 123, [123; 4]),
                true,
            ),
            // A URL keeps its port on every surface.
            (
                ("https://nas.home:8443", 443, [8443; 4]),
                ("nas.home", 8443, [8443; 4]),
                true,
            ),
            // A port written after the host wins over the port field.
            (
                ("nas.home:8443", 443, [8443; 4]),
                ("nas.home", 8443, [8443; 4]),
                true,
            ),
            (
                ("nas.home/dav:8443", 443, [8443; 4]),
                ("https://nas.home:8443", 443, [8443; 4]),
                true,
            ),
            // Another port: two servers.
            (
                ("h.test/dav:123", 8443, [123; 4]),
                ("h.test", 8443, [8443; 4]),
                false,
            ),
            // The GUI connect form still splits a bare `host:port` first.
            (
                ("h.test?v=a:123", 8443, [8443, 8443, 123, 8443]),
                ("h.test", 8443, [8443; 4]),
                false,
            ),
        ];
        for ((host_a, port_a, opens_a), (host_b, port_b, opens_b), shared) in pairs {
            assert_eq!(
                ports_the_surfaces_open(host_a, port_a),
                opens_a.map(Some),
                "{host_a}"
            );
            assert_eq!(
                ports_the_surfaces_open(host_b, port_b),
                opens_b.map(Some),
                "{host_b}"
            );
            assert_eq!(
                key(host_a, port_a) == key(host_b, port_b),
                shared,
                "{host_a} vs {host_b}"
            );
        }
        assert_eq!(
            ports_the_surfaces_open("https://nas.home:8443/dav", 443),
            [Some(8443); 4]
        );
        assert_eq!(key("https://nas.home:8443/dav", 443), key("nas.home", 8443));
        // Every surface opens 8443: the port written after the host wins.
        assert_eq!(
            ports_the_surfaces_open("nas.home:8443", 8443),
            [Some(8443); 4]
        );
        assert_eq!(key("nas.home:8443", 8443), key("nas.home", 8443));
        // A `{username}` template opens what its expansion opens.
        assert_eq!(
            ports_the_surfaces_open("nas.home/dav/{username}:8443", 443),
            [Some(8443); 4]
        );
        assert_eq!(
            key("nas.home/dav/{username}:8443", 443),
            key("nas.home/dav/alice:8443", 443)
        );
        assert_eq!(
            key("https://nas.home:8443/{username}", 443),
            key("nas.home", 8443)
        );
    }

    #[test]
    fn hosted_nextcloud_profiles_key_as_the_shared_table_says() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/hosted-nextcloud-dedup-cases.json"
        ))
        .unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() >= 10);
        for case in cases {
            let name = case["case"].as_str().unwrap();
            let view = ProfileView {
                id: name,
                protocol: "webdav",
                provider_id: case["providerId"].as_str(),
                host: case["host"].as_str().unwrap(),
                port: case["port"].as_u64().unwrap(),
                username: case["username"].as_str().unwrap(),
                used: None,
                total: None,
                options: None,
            };
            assert_eq!(dedup_key(&view), case["key"].as_str().unwrap(), "{name}");
        }
    }

    /// The same cases as `storageDedup.test.ts`: two keys of one workspace are
    /// one drive, wherever the profile keeps the workspace, and a profile that
    /// names none joins no other.
    #[test]
    fn native_dosya_profiles_key_by_their_workspace() {
        for (options, key) in [
            (
                serde_json::json!({ "workspace_id": "WS_1", "bucket": "ws_old" }),
                "api:dosya:ws_1",
            ),
            (
                serde_json::json!({ "workspace": " ws_1 " }),
                "api:dosya:ws_1",
            ),
            (serde_json::json!({ "bucket": "ws_1" }), "api:dosya:ws_1"),
            (serde_json::json!({ "bucket": "ws_2" }), "api:dosya:ws_2"),
            (serde_json::json!({ "bucket": "  " }), "id:p1"),
            (serde_json::Value::Null, "id:p1"),
        ] {
            let mut view = p(
                "p1",
                "dosya",
                Some("dosya"),
                "api.dosya.dev",
                443,
                "api-key",
                None,
                None,
            );
            view.options = Some(&options);
            assert_eq!(dedup_key(&view), key, "{options}");
        }
    }
}
