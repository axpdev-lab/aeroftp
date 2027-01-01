//! Shared types for storage providers
//!
//! This module contains all shared types used across different storage providers,
//! including configuration structs, file entry representations, and error types.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// Supported storage provider types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderType {
    /// Standard FTP (File Transfer Protocol)
    Ftp,
    /// FTP over TLS/SSL
    Ftps,
    /// SSH File Transfer Protocol
    Sftp,
    /// SCP over SSH, for servers without an SFTP subsystem (OpenWrt's
    /// Dropbear): transfers with `scp -t`/`scp -f`, everything else with
    /// POSIX shell commands. See `providers::scp`.
    Scp,
    /// WebDAV (Web Distributed Authoring and Versioning)
    WebDav,
    /// Amazon S3 and S3-compatible storage
    S3,
    /// AeroCloud - Personal multi-protocol cloud sync
    AeroCloud,
    /// Google Drive (OAuth2)
    GoogleDrive,
    /// Dropbox (OAuth2)
    Dropbox,
    /// Microsoft OneDrive (OAuth2)
    OneDrive,
    /// MEGA.nz Cloud Storage
    Mega,
    /// Proton Drive via the official Proton Drive CLI (user-installed)
    Proton,
    /// Box Cloud Storage (OAuth2)
    Box,
    /// pCloud (OAuth2)
    PCloud,
    /// Azure Blob Storage
    Azure,
    /// Filen.io (E2E Encrypted)
    Filen,
    /// 4shared (OAuth 1.0)
    FourShared,
    /// Zoho WorkDrive (OAuth2)
    ZohoWorkdrive,
    /// Internxt Drive (E2E Encrypted)
    Internxt,
    /// Infomaniak kDrive (Swiss Cloud)
    KDrive,
    /// Jottacloud (Norwegian Secure Cloud)
    Jottacloud,
    /// Drime Cloud (20GB Secure Cloud)
    DrimeCloud,
    /// FileLu Cloud Storage (API key authentication)
    FileLu,
    /// Koofr Cloud Storage (European, 10 GB free)
    Koofr,
    /// OpenDrive Cloud Storage
    OpenDrive,
    /// Yandex Disk (Russian cloud, 5 GB free)
    YandexDisk,
    /// GitHub (Repository & Releases browser)
    GitHub,
    /// GitLab (Repository browser, REST API v4)
    GitLab,
    /// OpenStack Swift Object Storage (Blomp, OVH, Rackspace)
    Swift,
    /// Google Photos (OAuth2, Photos Library API v1)
    GooglePhotos,
    /// Immich (Self-hosted photo/video management, API key auth)
    Immich,
    /// Twake Drive (Linagora cozy-stack, per-user instance, OAuth2 with
    /// dynamic client registration)
    Twake,
    /// ImageKit (media CDN + DAM filesystem API, private key auth)
    ImageKit,
    /// Uploadcare (EU media management, public key + secret key auth)
    Uploadcare,
    /// Backblaze B2 Cloud Storage (native API, applicationKeyId + applicationKey)
    Backblaze,
    /// Cloudinary (media management CDN, REST API, api_key + api_secret)
    /// Free tier: 25 monthly credits (1 credit = 1 GB storage OR 1 GB bandwidth
    /// OR 1000 transformations).
    Cloudinary,
    /// Dosya (native REST API, `dos_` API key auth, one workspace per profile)
    Dosya,
    /// Synthetic, in-process provider over an UNLOCKED vault (Cryptomator or
    /// `.aerovault`), used only by AeroMount Deliverable B to surface a decrypted
    /// vault as a read-only filesystem. Never created through the provider
    /// factory and never persisted to a profile; it has no network endpoint.
    AeroVaultMount,
    /// AeroShare peer drive (user-to-user E2EE folder over iroh). Browses the
    /// LOCAL replica folder kept fresh by the PeerRuntime sync task. Phase 1
    /// is read-only ("their drive"), the write direction lands in Phase 2.
    Peer,
    /// Portable device over MTP/WPD (phones, cameras). Session-only: opened
    /// from PLACES, never a saved server profile. Whole-file object transfer;
    /// no real mount / no drive letter. See APPENDIX-MTP.
    Mtp,
    /// A directory of this machine used as a remote, behind a path jail
    /// (`aeroftp-cli serve webdav /srv/share`, `ls file:///srv/share`). No
    /// network endpoint. See `providers::directory`.
    Local,
}

impl fmt::Display for ProviderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderType::Ftp => write!(f, "FTP"),
            ProviderType::Ftps => write!(f, "FTPS"),
            ProviderType::Sftp => write!(f, "SFTP"),
            ProviderType::Scp => write!(f, "SCP"),
            ProviderType::WebDav => write!(f, "WebDAV"),
            ProviderType::S3 => write!(f, "S3"),
            ProviderType::AeroCloud => write!(f, "AeroCloud"),
            ProviderType::GoogleDrive => write!(f, "Google Drive"),
            ProviderType::Dropbox => write!(f, "Dropbox"),
            ProviderType::OneDrive => write!(f, "OneDrive"),
            ProviderType::Mega => write!(f, "MEGA"),
            ProviderType::Proton => write!(f, "Proton Drive"),
            ProviderType::Box => write!(f, "Box"),
            ProviderType::PCloud => write!(f, "pCloud"),
            ProviderType::Azure => write!(f, "Azure Blob"),
            ProviderType::Filen => write!(f, "Filen"),
            ProviderType::FourShared => write!(f, "4shared"),
            ProviderType::ZohoWorkdrive => write!(f, "Zoho WorkDrive"),
            ProviderType::Internxt => write!(f, "Internxt Drive"),
            ProviderType::KDrive => write!(f, "kDrive"),
            ProviderType::Jottacloud => write!(f, "Jottacloud"),
            ProviderType::DrimeCloud => write!(f, "Drime"),
            ProviderType::FileLu => write!(f, "FileLu"),
            ProviderType::Koofr => write!(f, "Koofr"),
            ProviderType::OpenDrive => write!(f, "OpenDrive"),
            ProviderType::YandexDisk => write!(f, "Yandex Disk"),
            ProviderType::GitHub => write!(f, "GitHub"),
            ProviderType::GitLab => write!(f, "GitLab"),
            ProviderType::Swift => write!(f, "Swift"),
            ProviderType::GooglePhotos => write!(f, "Google Photos"),
            ProviderType::Immich => write!(f, "Immich"),
            ProviderType::Twake => write!(f, "Twake Drive"),
            ProviderType::ImageKit => write!(f, "ImageKit"),
            ProviderType::Uploadcare => write!(f, "Uploadcare"),
            ProviderType::Backblaze => write!(f, "Backblaze B2"),
            ProviderType::Cloudinary => write!(f, "Cloudinary"),
            ProviderType::Dosya => write!(f, "Dosya"),
            ProviderType::AeroVaultMount => write!(f, "AeroMount (unlocked vault)"),
            ProviderType::Peer => write!(f, "AeroShare"),
            ProviderType::Mtp => write!(f, "MTP"),
            ProviderType::Local => write!(f, "Local directory"),
        }
    }
}

impl ProviderType {
    /// Parse a provider token from a CLI-facing lowercase-ish string.
    pub fn from_lowercase(raw: &str) -> Option<Self> {
        crate::connection_manifest::provider_type(raw)
    }

    /// Get default port for this provider type
    pub fn default_port(&self) -> u16 {
        crate::connection_manifest::provider_spec(*self).map_or(0, |spec| spec.default_port)
    }

    /// Check if this provider uses encryption by default
    #[allow(dead_code)]
    pub fn uses_encryption(&self) -> bool {
        matches!(
            self,
            ProviderType::Ftps |
            ProviderType::Sftp |
            ProviderType::Scp |
            ProviderType::WebDav |
            ProviderType::S3 |
            ProviderType::AeroCloud |  // AeroCloud recommends FTPS
            ProviderType::GoogleDrive |
            ProviderType::Dropbox |
            ProviderType::OneDrive |
            ProviderType::Mega |
            ProviderType::Proton |
            ProviderType::Box |
            ProviderType::PCloud |
            ProviderType::Azure |
            ProviderType::Filen |
            ProviderType::FourShared |
            ProviderType::ZohoWorkdrive |
            ProviderType::Internxt |
            ProviderType::KDrive |
            ProviderType::Jottacloud |
            ProviderType::DrimeCloud |
            ProviderType::FileLu |
            ProviderType::Koofr |
            ProviderType::OpenDrive |
            ProviderType::YandexDisk |
            ProviderType::GitHub |
            ProviderType::GitLab |
            ProviderType::Swift |
            ProviderType::GooglePhotos |
            ProviderType::Immich |
            ProviderType::Twake |
            ProviderType::ImageKit |
            ProviderType::Uploadcare |
            ProviderType::Backblaze |
            ProviderType::Cloudinary |
            ProviderType::Dosya |
            ProviderType::Peer // E2EE per-drive content key + sealed capabilities
        )
    }

    /// Check if this provider requires OAuth2 authentication
    #[allow(dead_code)]
    pub fn requires_oauth2(&self) -> bool {
        matches!(
            self,
            ProviderType::GoogleDrive
                | ProviderType::Dropbox
                | ProviderType::OneDrive
                | ProviderType::Box
                | ProviderType::PCloud
                | ProviderType::ZohoWorkdrive
                | ProviderType::GooglePhotos
        )
    }

    /// Check if this is an AeroCloud provider (uses FTP backend with sync)
    #[allow(dead_code)]
    pub fn is_aerocloud(&self) -> bool {
        matches!(self, ProviderType::AeroCloud)
    }

    /// Access-method label for the benchmark "Protocol" column (issue #277).
    ///
    /// The Display name already answers "which service" (kDrive, Koofr, ...),
    /// so the Protocol column answers "how do we reach it": the wire protocol
    /// for the transport providers, or the authentication/API class for the
    /// native ones (OAuth 2.0, OAuth 1.0, REST API). This keeps the two columns
    /// from duplicating each other for native providers, where the Display name
    /// and a raw `provider_type()` string were previously near-identical.
    ///
    /// The label reflects the actual transport the factory built: a Koofr or
    /// pCloud profile connected over WebDAV reports `WebDAV` here, while the
    /// same company over its native API reports `REST API`.
    pub fn access_label(&self) -> &'static str {
        match self {
            // Wire transport protocols: the protocol is the access method.
            ProviderType::Ftp => "FTP",
            ProviderType::Ftps => "FTPS",
            ProviderType::Sftp => "SFTP",
            ProviderType::Scp => "SCP",
            ProviderType::WebDav => "WebDAV",
            ProviderType::S3 => "S3",
            ProviderType::Azure => "Azure Blob",
            ProviderType::Swift => "Swift",
            // OAuth 2.0 authorization-code / device-flow providers.
            ProviderType::GoogleDrive
            | ProviderType::Dropbox
            | ProviderType::OneDrive
            | ProviderType::Box
            | ProviderType::PCloud
            | ProviderType::ZohoWorkdrive
            | ProviderType::GooglePhotos
            | ProviderType::Jottacloud
            | ProviderType::YandexDisk
            | ProviderType::Twake
            | ProviderType::GitHub => "OAuth 2.0",
            // OAuth 1.0 (4shared is the only one remaining).
            ProviderType::FourShared => "OAuth 1.0",
            // Token / API-key / Basic / session REST APIs.
            ProviderType::KDrive
            | ProviderType::DrimeCloud
            | ProviderType::FileLu
            | ProviderType::Koofr
            | ProviderType::OpenDrive
            | ProviderType::GitLab
            | ProviderType::Immich
            | ProviderType::ImageKit
            | ProviderType::Uploadcare
            | ProviderType::Backblaze
            | ProviderType::Cloudinary
            | ProviderType::Dosya
            | ProviderType::Mega
            | ProviderType::Filen
            | ProviderType::Internxt => "REST API",
            ProviderType::Proton => "CLI",
            // Special / non-standard transports.
            ProviderType::AeroCloud => "AeroCloud",
            ProviderType::Peer => "P2P (iroh)",
            ProviderType::Mtp => "MTP",
            ProviderType::AeroVaultMount => "local vault",
            ProviderType::Local => "local filesystem",
        }
    }
}

/// Generic provider configuration
///
/// This struct can be used to configure any provider type.
/// Provider-specific fields are stored in the `extra` HashMap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Display name for this connection
    pub name: String,
    /// Provider type
    pub provider_type: ProviderType,
    /// Host/endpoint URL
    pub host: String,
    /// Port number (uses default if None)
    pub port: Option<u16>,
    /// Username for authentication
    pub username: Option<String>,
    /// Password for authentication
    pub password: Option<String>,
    /// Initial path to navigate to after connection
    pub initial_path: Option<String>,
    /// Extra provider-specific options
    #[serde(default)]
    pub extra: std::collections::HashMap<String, String>,
}

impl ProviderConfig {
    /// Get the effective port (default or specified)
    pub fn effective_port(&self) -> u16 {
        self.port
            .filter(|port| *port != 0)
            .unwrap_or_else(|| self.default_port())
    }

    /// The port used when none is set: the provider preset's, else the
    /// protocol's.
    pub fn default_port(&self) -> u16 {
        let preset_port = || {
            let id = self.extra.get("provider_id").or_else(|| {
                self.extra
                    .get(crate::profile_loader::S3_PROVIDER_ID_META_KEY)
            })?;
            let spec = crate::connection_manifest::provider_spec(self.provider_type)?;
            let preset = crate::connection_manifest::preset(id)
                .filter(|preset| preset.protocol == spec.token)?;
            preset
                .defaults
                .get("port")?
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
        };
        preset_port().unwrap_or_else(|| self.provider_type.default_port())
    }
}

/// Version tag of [`destination_digest`]. A digest recorded under another
/// version equals nothing the current code computes, so whatever was bound to
/// it (a bisync history, an opened base) is read as bound to nothing.
pub const DESTINATION_DIGEST_VERSION: &str = "d1";

/// One opaque, versioned digest of `parts`: the value two connections, or a
/// connection and a stored history, are compared by. It carries no secret and
/// no URL in the clear (review on #1712, CR13 round 2, #21 and #22).
pub fn destination_digest(parts: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{DESTINATION_DIGEST_VERSION}:{:x}",
        Sha256::digest(parts.to_string().as_bytes())
    )
}

/// Options that say how a connection is made, not where it lands: host-key
/// trust, the SCP fallback, certificate checks, the PASV address policy and
/// the key file. The CLI sets them per run from flags (`--trust-host-key`,
/// `--no-scp-fallback`, `--insecure`, `--key`, ...), so a bisync history or a
/// bound profile must not read a cron run without a flag as another
/// destination than the first run made with it.
const TRANSPORT_POLICY_OPTIONS: [&str; 5] = [
    "trust_unknown_hosts",
    "allow_scp_fallback",
    "verify_cert",
    "trust_pasv_address",
    "private_key_path",
];

/// The options of a connection in one canonical order, the secret ones and
/// the transport policy ones ([`TRANSPORT_POLICY_OPTIONS`]) left out
/// ([`crate::ai_tools::is_secret_approval_key`]): what a destination digest
/// reads of `extra`.
pub fn non_secret_destination_options(
    options: &std::collections::HashMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    options
        .iter()
        .filter(|(key, _)| !crate::ai_tools::is_secret_approval_key(key))
        .filter(|(key, _)| !TRANSPORT_POLICY_OPTIONS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

impl ProviderConfig {
    /// Where a connection built from this configuration lands, as the parts
    /// of a [`destination_digest`]: the provider, the login, the endpoint and
    /// the non-secret options (preset, container, ...). The endpoint is what
    /// the provider really opens, with the scheme and the DNS name folded to
    /// lower case and the path, query and fragment of a gateway or a
    /// collection kept letter for letter ([`fold_endpoint_case`]):
    /// - WebDAV: the URL the provider opens ([`WebDavConfig::opened_url`], the
    ///   function the provider is built with: the preset's port, the scheme it
    ///   resolves, a `base_path` spliced only when the host has no path of its
    ///   own) and what it serves. `serves_single_file` is the connect's
    ///   answer (`StorageProvider::serves_single_file`): `Some(false)` is a
    ///   folder, whose trailing slashes are trimmed as every request trims
    ///   them; `Some(true)` is a single file, whose URL is kept as written,
    ///   because `/item` serving a file and `/item/` serving a folder are two
    ///   resources (the MCP binds an apply the same way); `None` is a
    ///   connection not made yet, whose URL is kept as written and which
    ///   equals neither known mode.
    /// - S3: the endpoint, path style, bucket and region the provider really
    ///   uses ([`S3Config::from_provider_config`], read as the MCP's
    ///   `connection_target_destination` reads it), so a gateway path or a
    ///   bucket is part of it and a spelling the provider ignores is not.
    /// - Every other provider: the host and the effective port.
    ///
    /// The start folder is not part of it: the caller adds the base it
    /// settled on. `None` when the configuration opens nothing (a WebDAV URL
    /// that cannot be built, an S3 configuration the provider refuses): two
    /// of them are never the same destination.
    pub fn destination_parts(&self, serves_single_file: Option<bool>) -> Option<serde_json::Value> {
        let mut options = non_secret_destination_options(&self.extra);
        let endpoint = match self.provider_type {
            ProviderType::WebDav => {
                options.remove("base_path");
                options.remove("basePath");
                let url = fold_endpoint_case(&WebDavConfig::opened_url(self).ok()?);
                let cut = url.find(['?', '#']).unwrap_or(url.len());
                let (path, tail) = url.split_at(cut);
                let (path, serves) = match serves_single_file {
                    Some(false) => (path.trim_end_matches('/'), "directory"),
                    Some(true) => (path, "file"),
                    None => (path, "unproven"),
                };
                serde_json::json!({"url": format!("{path}{tail}"), "serves": serves})
            }
            ProviderType::S3 => {
                let s3 = S3Config::from_provider_config(self).ok()?;
                // Read through the provider's own resolution above: the raw
                // spellings of the same four values stay out of the options.
                for key in ["endpoint", "bucket", "region", "path_style"] {
                    options.remove(key);
                }
                serde_json::json!({
                    "endpoint": s3
                        .endpoint
                        .as_deref()
                        .map(|endpoint| fold_endpoint_case(endpoint).trim_end_matches('/').to_string()),
                    "pathStyle": s3.path_style,
                    "bucket": s3.bucket,
                    "region": s3.region,
                })
            }
            _ => serde_json::json!(format!(
                "{}:{}",
                fold_endpoint_case(self.host.trim()).trim_end_matches('/'),
                self.effective_port()
            )),
        };
        Some(serde_json::json!([
            "conn",
            format!("{:?}", self.provider_type),
            self.username.clone().unwrap_or_default(),
            endpoint,
            options,
        ]))
    }
}

/// `raw` read as an endpoint: the scheme and the host name, which URL syntax
/// and DNS treat as case-insensitive, are lowered; the user information and
/// everything after the authority (path, query, fragment) are kept letter for
/// letter, because a gateway or a collection can tell `/Team` from `/team`
/// (review on #1712, CR13 round 2, #14, #21 and #22). A `://` after a `/`,
/// `?` or `#` is part of the path or the query, not a scheme.
fn fold_endpoint_case(raw: &str) -> String {
    let scheme_end = raw
        .find("://")
        .filter(|at| !raw[..*at].contains(['/', '?', '#']));
    let (scheme, rest) = match scheme_end {
        Some(at) => (
            format!("{}://", raw[..at].to_ascii_lowercase()),
            &raw[at + 3..],
        ),
        None => (String::new(), raw),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (userinfo, host) = match authority.rfind('@') {
        Some(at) => authority.split_at(at + 1),
        None => ("", authority),
    };
    format!("{scheme}{userinfo}{}{tail}", host.to_ascii_lowercase())
}

impl ProviderConfig {
    /// A3-05: Explicitly zeroize the password field to reduce credential exposure in memory.
    /// Call this after the password has been consumed (e.g., converted to SecretString).
    /// Cannot use `impl Drop` because ProviderConfig derives Clone and uses partial moves
    /// across 20+ provider modules: Drop trait would break `..config.clone()` patterns.
    /// TODO: migrate `password: Option<String>` to `Option<SecretString>` for automatic zeroization.
    pub fn zeroize_password(&mut self) {
        use zeroize::Zeroize;
        if let Some(ref mut pwd) = self.password {
            pwd.zeroize();
        }
    }
}

/// TLS mode for FTP connections
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FtpTlsMode {
    /// Plain FTP (no encryption)
    #[default]
    None,
    /// Explicit TLS (AUTH TLS on port 21) - required
    Explicit,
    /// Implicit TLS (direct TLS on port 990)
    Implicit,
    /// Try explicit TLS, fall back to plain if unsupported
    ExplicitIfAvailable,
}

/// FTP-specific configuration
#[derive(Debug, Clone)]
pub struct FtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: secrecy::SecretString,
    pub tls_mode: FtpTlsMode,
    pub verify_cert: bool,
    pub initial_path: Option<String>,
    /// Use the address a PASV reply names for the data connection. Off by
    /// default: the data connection goes to the control connection's peer
    /// with the PASV port, as curl does since 7.74, so a server cannot steer
    /// the client to another host (#1506 Requested 188). On only for a server
    /// that serves data from another address (`trust_pasv_address`).
    pub trust_pasv_address: bool,
}

impl FtpConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let tls_mode = config
            .extra
            .get("tls_mode")
            .map(|v| match v.as_str() {
                "explicit" => FtpTlsMode::Explicit,
                "implicit" => FtpTlsMode::Implicit,
                "explicit_if_available" => FtpTlsMode::ExplicitIfAvailable,
                _ => FtpTlsMode::None,
            })
            .unwrap_or_else(|| {
                if config.provider_type == ProviderType::Ftps {
                    FtpTlsMode::Implicit
                } else {
                    FtpTlsMode::None
                }
            });

        let verify_cert = config
            .extra
            .get("verify_cert")
            .map(|v| v != "false")
            .unwrap_or(true);

        Ok(Self {
            host: config.host.clone(),
            port: config.effective_port(),
            username: config
                .username
                .clone()
                .unwrap_or_else(|| "anonymous".to_string()),
            password: secrecy::SecretString::from(config.password.clone().unwrap_or_default()),
            tls_mode,
            verify_cert,
            initial_path: config.initial_path.clone(),
            trust_pasv_address: config
                .extra
                .get("trust_pasv_address")
                .is_some_and(|v| v == "true"),
        })
    }
}

/// WebDAV-specific configuration
#[derive(Debug, Clone)]
pub struct WebDavConfig {
    /// Full URL to WebDAV endpoint (e.g., https://cloud.example.com/remote.php/dav/files/user/)
    pub url: String,
    pub username: String,
    pub password: secrecy::SecretString,
    pub initial_path: Option<String>,
    /// Optional saved-profile preset id (`nextcloud`, `koofr`, `megacmd`, ...).
    ///
    /// This is more reliable than URL inspection for self-hosted profiles
    /// whose URL is a bare cloud hostname and whose DAV root is carried in
    /// `initial_path`.
    pub provider_id: Option<String>,
    /// Whether to verify TLS certificates (default: true). Set to false for self-signed certs.
    pub verify_cert: bool,
    /// Whether requests should omit Authorization headers.
    pub anonymous: bool,
}

fn parse_webdav_url_for_inspection(raw: &str) -> Option<url::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some((scheme, rest)) = trimmed.split_once("://") {
        match scheme.to_ascii_lowercase().as_str() {
            "http" | "webdav" | "dav" => format!("http://{rest}"),
            "https" | "webdavs" | "davs" => format!("https://{rest}"),
            _ => trimmed.to_string(),
        }
    } else {
        format!("http://{trimmed}")
    };
    url::Url::parse(&normalized).ok()
}

/// Whether a WebDAV host or URL string already carries a non-root path
/// segment after the authority (e.g. `https://dav.example/dav`, not `/`).
pub(crate) fn webdav_host_has_own_path(host: &str) -> bool {
    if let Some(parsed) = parse_webdav_url_for_inspection(host) {
        return !parsed.path().trim().trim_matches('/').is_empty();
    }
    let after_scheme = host.split_once("://").map(|(_, rest)| rest).unwrap_or(host);
    let before_query = after_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(after_scheme);
    before_query
        .find('/')
        .is_some_and(|idx| !before_query[idx..].trim().trim_matches('/').is_empty())
}

/// Whether the authority of a WebDAV server field (`[scheme://][user@]host`,
/// up to its first `/`, `?` or `#`) is an IPv6 address without brackets: a
/// host name with more than one `:`, which no `host:port` can be.
fn authority_is_bare_ipv6(host: &str) -> bool {
    let rest = host.split_once("://").map_or(host, |(_, rest)| rest);
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let name = &authority[authority.rfind('@').map_or(0, |at| at + 1)..];
    !name.starts_with('[') && name.matches(':').count() > 1
}

/// Puter's preset id, and the literal user Puter's WebDAV expects for token auth.
const PUTER_PROVIDER_ID: &str = "puter-webdav";
const PUTER_TOKEN_USER: &str = "-token";

/// The user sent to Puter. The form holds the Puter account (it names the
/// WebDAV root, `https://dav.puter.com/{username}`), and Puter signs in with an
/// API token only, sent as the password with the literal user `-token`. A
/// saved profile that already says `-token` (the old form, with the account in
/// its endpoint) is kept as it is.
fn puter_wire_user(account: &str) -> Result<String, ProviderError> {
    let account = account.trim();
    if account == PUTER_TOKEN_USER {
        return Ok(PUTER_TOKEN_USER.to_string());
    }
    if account.contains('@') {
        return Err(ProviderError::InvalidConfig(
            "Puter needs your Puter username (Settings > Account > Username), not your email address"
                .to_string(),
        ));
    }
    Ok(PUTER_TOKEN_USER.to_string())
}

/// Export-side view of the same Puter guard: a `puter-webdav` profile whose
/// username is an email is refused at connect time, so an exporter must skip
/// it with the identical reason instead of writing a profile no tool can use.
/// One implementation: this only calls [`puter_wire_user`].
pub(crate) fn puter_export_username_guard(
    provider_id: Option<&str>,
    username: &str,
) -> Result<(), String> {
    if provider_id == Some(PUTER_PROVIDER_ID) {
        puter_wire_user(username)
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

/// Export-side wire user: for `puter-webdav` the literal `-token` (the
/// account names the WebDAV root in the URL, the API token is the password),
/// every other provider passes through unchanged. The export guard has
/// already refused an email account by the time an exporter writes the user
/// line, so the error arm keeps the raw username rather than panicking.
pub(crate) fn puter_export_wire_user(provider_id: Option<&str>, username: &str) -> String {
    if provider_id == Some(PUTER_PROVIDER_ID) {
        puter_wire_user(username).unwrap_or_else(|_| username.to_string())
    } else {
        username.to_string()
    }
}

impl WebDavConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let url = Self::opened_url(config)?;
        let username = config.username.clone().unwrap_or_default();
        let initial_path = config
            .initial_path
            .as_ref()
            .map(|p| crate::connection_manifest::expand_username_in_path(p, &username))
            .transpose()
            .map_err(ProviderError::InvalidConfig)?;
        let provider_id = config
            .extra
            .get("provider_id")
            .or_else(|| config.extra.get("providerId"))
            .or_else(|| config.extra.get(super::mega_df::PROVIDER_ID_META_KEY))
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());

        // Puter signs in with an API token only: the URL keeps the account
        // (it names the WebDAV root), and only the user on the wire becomes
        // the literal `-token`.
        let username = if provider_id.as_deref() == Some(PUTER_PROVIDER_ID) {
            puter_wire_user(&username)?
        } else {
            username
        };

        let verify_cert = config
            .extra
            .get("verify_cert")
            .map(|v| v != "false")
            .unwrap_or(true);
        let anonymous = config
            .extra
            .get("anonymous")
            .map(|v| v == "true")
            .unwrap_or(false);

        Ok(Self {
            url,
            username,
            password: secrecy::SecretString::from(config.password.clone().unwrap_or_default()),
            initial_path,
            provider_id,
            verify_cert,
            anonymous,
        })
    }

    /// The URL a WebDAV provider built from `config` opens: scheme and port
    /// resolved, `base_path` spliced only when the host carries no path of
    /// its own, the `{username}` template filled. The one builder of that
    /// URL: [`Self::from_provider_config`] opens it, and the MCP preview
    /// binds an apply to it (`ai_core::credential_provider::connection_destination`),
    /// so the two can never name different collections.
    pub(crate) fn opened_url(config: &ProviderConfig) -> Result<String, ProviderError> {
        Self::opened_url_reading(config, true)
    }

    /// [`Self::opened_url`] as it was before a port written inside a
    /// schemeless server field was honored and before the port field was
    /// applied to a server URL with a scheme: the URL authority kept whole
    /// and the separate port field deciding the port of a schemeless host.
    /// Only for the GUI sync target (`cloud_provider_factory::gui_target_identity`),
    /// which must tell a profile that now opens another endpoint from one
    /// that opens the same.
    pub(crate) fn opened_url_before_written_port(
        config: &ProviderConfig,
    ) -> Result<String, ProviderError> {
        Self::opened_url_reading(config, false)
    }

    fn opened_url_reading(
        config: &ProviderConfig,
        honor_written_port: bool,
    ) -> Result<String, ProviderError> {
        // Build WebDAV URL from host. Three knobs decide the scheme, in order:
        //   1. Explicit scheme prefix on `host` (`http://...` / `https://...`)
        //      always wins.
        //   2. `extra["tls_mode"]` ("http", "https", "auto"). Default "auto".
        //   3. Auto rules: port 443 → https, port 80 → http, otherwise infer
        //      from the host: localhost / 127.0.0.1 / RFC1918 / `*.local` /
        //      Filen Desktop hostnames default to http (their local servers
        //      don't speak TLS by default), everything else falls back to
        //      https. This keeps the public-internet default safe but unblocks
        //      local network drives such as Filen Desktop's WebDAV bridge
        //      (port 1900) and MEGAcmd (port 4443).
        // A port written inside a schemeless host (`192.168.1.5:5005/dav`,
        // or after its path, `nas/dav:5005`, the form CloudPanel saves) is
        // the port the URL reaches and wins over the separate field, so it
        // is the port the scheme is resolved from. A host with an explicit
        // HTTP/WebDAV scheme keeps its scheme, and a port field other than
        // 0, the scheme default and the other scheme's default (443 on http,
        // 80 on https) is written into its authority when the
        // authority names no port (`util::endpoint::webdav_scheme_url`).
        // A schemeless field is read by the
        // one rule every reader of a server field shares
        // (`util::endpoint::read_server_field`: AeroCloud, AeroAgent, the AI
        // worker and the dav folder identity split it the same way), so one
        // saved profile opens one URL whichever surface built the config
        // (review on #1712, round 12). A written port 0 is no port: the
        // default.
        let trimmed_host = config.host.trim();
        // An IPv6 address must be bracketed: unbracketed, its last group
        // reads as a port (`2001:db8::1` as `2001:db8:` on port 1), so it is
        // refused here, before any request, rather than cut or guessed.
        if authority_is_bare_ipv6(trimmed_host) {
            return Err(ProviderError::InvalidConfig(
                "An IPv6 address in the WebDAV server field must be written in brackets, such as [2001:db8::1]".to_string(),
            ));
        }
        let (schemeless_host, embedded_port) =
            if !honor_written_port || trimmed_host.contains("://") {
                (trimmed_host.to_string(), None)
            } else {
                crate::util::endpoint::read_server_field(trimmed_host)
            };
        let port = match embedded_port {
            Some(0) => config.default_port(),
            Some(port) => port,
            None => config.effective_port(),
        };
        let tls_mode = config
            .extra
            .get("tls_mode")
            .map(|v| v.to_ascii_lowercase())
            .unwrap_or_else(|| "auto".to_string());

        let resolved_scheme = match tls_mode.as_str() {
            "http" => "http",
            "https" => "https",
            _ => match port {
                443 => "https",
                80 => "http",
                _ => {
                    if Self::is_local_or_filen_host(&config.host) {
                        "http"
                    } else {
                        "https"
                    }
                }
            },
        };

        // Suppress port suffix when it matches the implied default for the
        // resolved scheme so URLs stay clean for traditional WebDAV servers.
        let port_suffix = match (resolved_scheme, port) {
            ("https", 443) | ("http", 80) => String::new(),
            _ => format!(":{}", port),
        };

        let url_port = if honor_written_port {
            config.port
        } else {
            None
        };
        let mut raw_url = if let Some((scheme, rest)) = trimmed_host.split_once("://") {
            match scheme.to_ascii_lowercase().as_str() {
                "http" | "webdav" | "dav" => {
                    crate::util::endpoint::webdav_scheme_url("http", rest, url_port)
                }
                "https" | "webdavs" | "davs" => {
                    crate::util::endpoint::webdav_scheme_url("https", rest, url_port)
                }
                _ => format!("{}://{}{}", resolved_scheme, trimmed_host, port_suffix),
            }
        } else {
            let trimmed_host = schemeless_host.as_str();
            let path_sep = trimmed_host.find(['/', '?', '#']);
            match path_sep {
                Some(idx) if trimmed_host.as_bytes()[idx] == b'/' => {
                    let (h, rest_with_slash) = trimmed_host.split_at(idx);
                    let rest = &rest_with_slash[1..];
                    if rest.trim_matches('/').is_empty() {
                        format!("{}://{}{}", resolved_scheme, h, port_suffix)
                    } else {
                        format!("{}://{}{}/{}", resolved_scheme, h, port_suffix, rest)
                    }
                }
                Some(idx) => {
                    let (h, suffix_qf) = trimmed_host.split_at(idx);
                    format!("{}://{}{}{}", resolved_scheme, h, port_suffix, suffix_qf)
                }
                None => format!("{}://{}{}", resolved_scheme, trimmed_host, port_suffix),
            }
        };

        // Keep {username} placeholders untouched through URL inspection and
        // `base_path` splicing, then expand the URL placeholder ONCE (the
        // start folder's is expanded by `from_provider_config`).
        let username = config.username.clone().unwrap_or_default();
        let has_own_path = webdav_host_has_own_path(&raw_url);

        if !has_own_path {
            if let Some(base) = config
                .extra
                .get("base_path")
                .or_else(|| config.extra.get("basePath"))
                .map(String::as_str)
                .filter(|s| !s.trim().trim_matches('/').is_empty())
            {
                let suffix = if base.starts_with('/') {
                    base.to_string()
                } else {
                    format!("/{base}")
                };
                let qf_idx = raw_url.find(['?', '#']).unwrap_or(raw_url.len());
                let (base_part, qf_tail) = raw_url.split_at(qf_idx);
                raw_url = format!("{}{}{}", base_part.trim_end_matches('/'), suffix, qf_tail);
            }
        }

        crate::connection_manifest::expand_username_in_url(&raw_url, &username)
            .map_err(ProviderError::InvalidConfig)
    }

    /// Returns true when the host targets a local-only WebDAV bridge (Filen
    /// Desktop, MEGAcmd, OpenDrive Desktop, custom localhost gateways) so we
    /// know to default to HTTP on non-standard ports. The decision is based
    /// purely on the host string: no DNS lookup, no IP stack heuristic.
    pub(crate) fn is_local_or_filen_host(host: &str) -> bool {
        // The host the request reaches, never a split string: `10.example.com`
        // and `192.168.1.1.attacker.com` used to count as private here and get
        // plain HTTP with Basic credentials on a public network (#1506
        // Requested 188).
        let Some(host) = crate::util::endpoint::endpoint_host(host) else {
            return false;
        };
        host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".local")
            || host == "local.webdav.filen.io"
            || host == "local.s3.filen.io"
            || crate::util::endpoint::host_is_private_ip(&host)
    }
}

#[cfg(test)]
mod webdav_config_tests {
    use super::*;

    /// The plain HTTP host rule is shared with the GUI's endpoint spelling
    /// (`isLocalOrFilenHost` in src/utils/legacyStartFolder.ts): both read
    /// one case table, so a stored Jianguoyun answer means the same endpoint
    /// on both sides (review on #1712).
    /// A port written inside a schemeless host resolves the scheme as the
    /// separate port field does, so the MCP and CLI producer (the host as
    /// written, no port field) and the AeroCloud producer (the port split
    /// out by `parse_server_field`) build one URL, the one the dav folder
    /// identity names (review on #1712).
    #[test]
    fn a_port_written_in_a_schemeless_host_resolves_the_scheme() {
        for (written, scheme, url) in [
            ("127.0.0.1:1900/dav", None, "http://127.0.0.1:1900/dav"),
            (
                "dav.example.org:8443/dav",
                None,
                "https://dav.example.org:8443/dav",
            ),
            ("127.0.0.1:443/dav", None, "https://127.0.0.1/dav"),
            // An explicit scheme still wins.
            (
                "127.0.0.1:1900/dav",
                Some("https"),
                "https://127.0.0.1:1900/dav",
            ),
        ] {
            let as_written = build(written, None, scheme).url;
            let (split_host, split_port) =
                crate::cloud_provider_factory::parse_server_field(written);
            let split = build(&split_host, split_port, scheme).url;
            assert_eq!(as_written, url, "{written}");
            assert_eq!(split, url, "{written} split");
            let mut profile = serde_json::json!({ "host": written });
            if let Some(scheme) = scheme {
                profile["options"] = serde_json::json!({ "webdavScheme": scheme });
            }
            assert_eq!(
                crate::jianguoyun_dav_folder::endpoint_of(&profile)
                    .0
                    .as_deref(),
                Some(url),
                "{written} identity"
            );
        }
    }

    #[test]
    fn the_local_host_rule_matches_the_shared_case_table() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../../src/shared/local-host-cases.json"))
                .unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() > 20);
        for case in cases {
            let host = case["host"].as_str().unwrap();
            assert_eq!(
                WebDavConfig::is_local_or_filen_host(host),
                case["local"].as_bool().unwrap(),
                "{host:?}"
            );
        }
    }

    fn build(host: &str, port: Option<u16>, tls_mode: Option<&str>) -> WebDavConfig {
        let mut extra = std::collections::HashMap::new();
        if let Some(m) = tls_mode {
            extra.insert("tls_mode".to_string(), m.to_string());
        }
        let cfg = ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::WebDav,
            host: host.to_string(),
            port,
            username: Some("u".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        WebDavConfig::from_provider_config(&cfg).unwrap()
    }

    #[test]
    fn auto_picks_http_for_filen_local_hostname() {
        let cfg = build("local.webdav.filen.io", Some(1900), None);
        assert_eq!(cfg.url, "http://local.webdav.filen.io:1900");
    }

    #[test]
    fn auto_picks_http_for_localhost_with_custom_port() {
        let cfg = build("127.0.0.1", Some(1900), None);
        assert_eq!(cfg.url, "http://127.0.0.1:1900");
        let cfg = build("localhost", Some(4443), None);
        assert_eq!(cfg.url, "http://localhost:4443");
    }

    #[test]
    fn auto_picks_http_for_rfc1918_with_custom_port() {
        let cfg = build("192.168.1.50", Some(8080), None);
        assert_eq!(cfg.url, "http://192.168.1.50:8080");
        let cfg = build("10.0.0.5", Some(1900), None);
        assert_eq!(cfg.url, "http://10.0.0.5:1900");
        let cfg = build("172.20.10.1", Some(8443), None);
        assert_eq!(cfg.url, "http://172.20.10.1:8443");
    }

    /// #1506 Requested 188: a public name that only looks private gets HTTPS,
    /// never plain HTTP with Basic credentials.
    #[test]
    fn auto_picks_https_for_hosts_that_only_look_private() {
        for host in [
            "10.example.com",
            "192.168.1.1.attacker.com",
            "172.20.0.1.x.com",
            "169.254.1.1.evil.net",
            "evil.com?.local",
            "127.evil.com",
        ] {
            let cfg = build(host, Some(8080), None);
            assert!(cfg.url.starts_with("https://"), "{host}: {}", cfg.url);
        }
        // A link-local and an IPv6 loopback literal stay local.
        assert!(build("169.254.10.20", Some(8080), None)
            .url
            .starts_with("http://"));
        assert!(build("[::1]", Some(1900), None).url.starts_with("http://"));
    }

    #[test]
    fn auto_picks_https_for_public_host_with_custom_port() {
        let cfg = build("cloud.example.com", Some(8443), None);
        assert_eq!(cfg.url, "https://cloud.example.com:8443");
    }

    #[test]
    fn explicit_tls_mode_overrides_auto() {
        let cfg = build("cloud.example.com", Some(80), Some("https"));
        assert_eq!(cfg.url, "https://cloud.example.com:80");
        let cfg = build("local.webdav.filen.io", Some(1900), Some("https"));
        assert_eq!(cfg.url, "https://local.webdav.filen.io:1900");
        let cfg = build("cloud.example.com", Some(443), Some("http"));
        assert_eq!(cfg.url, "http://cloud.example.com:443");
    }

    #[test]
    fn explicit_scheme_in_host_wins_over_everything() {
        let cfg = build("https://cloud.example.com:1234", Some(80), Some("http"));
        assert_eq!(cfg.url, "https://cloud.example.com:1234");
    }

    #[test]
    fn explicit_scheme_urls_honor_the_port_field() {
        for (host, port, expected) in [
            (
                "https://cloud.example.com/dav",
                Some(8443),
                "https://cloud.example.com:8443/dav",
            ),
            ("http://host/dav", Some(5005), "http://host:5005/dav"),
            ("webdav://host/dav", Some(5005), "http://host:5005/dav"),
            ("webdavs://host/dav", Some(5005), "https://host:5005/dav"),
            ("dav://host/dav", Some(5005), "http://host:5005/dav"),
            ("davs://host/dav", Some(8443), "https://host:8443/dav"),
            // A port in the URL's authority always wins.
            ("https://host:9443/dav", Some(8443), "https://host:9443/dav"),
            ("http://host:9443/dav", Some(8443), "http://host:9443/dav"),
            // Scheme defaults, missing port and port 0 write no suffix.
            ("https://host/dav", Some(443), "https://host/dav"),
            ("https://host/dav", None, "https://host/dav"),
            ("https://host/dav", Some(0), "https://host/dav"),
            ("http://host/dav", Some(80), "http://host/dav"),
            ("http://host/dav", None, "http://host/dav"),
            ("http://host/dav", Some(0), "http://host/dav"),
            // Port 443 is the WebDAV port field's form default: `http://` left
            // on the untouched field still opens plain HTTP on 80.
            ("http://nas.local/dav", Some(443), "http://nas.local/dav"),
            ("webdav://nas.local/dav", Some(443), "http://nas.local/dav"),
            // Symmetric leftover port rule: 80 on an https URL is the other
            // scheme's default port field and is omitted. A port 80 written
            // in the URL authority still wins and stays spelled out.
            ("https://host/dav", Some(80), "https://host/dav"),
            ("webdavs://host/dav", Some(80), "https://host/dav"),
            ("davs://host/dav", Some(80), "https://host/dav"),
            ("https://host:80/dav", Some(80), "https://host:80/dav"),
            ("http://host:443/dav", Some(443), "http://host:443/dav"),
            // Authority shapes and the rest of the URL survive intact.
            ("https://[::1]/dav", Some(8443), "https://[::1]:8443/dav"),
            (
                "https://user@host/dav",
                Some(8443),
                "https://user@host:8443/dav",
            ),
            (
                "https://host/dav?x=1",
                Some(8443),
                "https://host:8443/dav?x=1",
            ),
            (
                "HTTPS://Host.Example/dav#frag",
                Some(8443),
                "https://Host.Example:8443/dav#frag",
            ),
        ] {
            assert_eq!(build(host, port, None).url, expected, "{host} on {port:?}");
        }

        let cfg = |host: &str, port: Option<u16>| ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::WebDav,
            host: host.to_string(),
            port,
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra: std::collections::HashMap::new(),
        };
        assert_eq!(
            WebDavConfig::from_provider_config(&cfg(
                "https://host/remote.php/dav/files/{username}/",
                Some(8443)
            ))
            .unwrap()
            .url,
            "https://host:8443/remote.php/dav/files/alice/"
        );

        // The pre-fix URL reader keeps ignoring the port field on scheme URLs
        // (for the GUI sync target identity migration), and agrees with the
        // current reader where the endpoint did not move.
        let moved = cfg("https://host/dav", Some(8443));
        assert_eq!(
            WebDavConfig::opened_url_before_written_port(&moved).unwrap(),
            "https://host/dav"
        );
        assert_eq!(
            WebDavConfig::opened_url(&moved).unwrap(),
            "https://host:8443/dav"
        );
        let same = cfg("http://host/dav", Some(443));
        assert_eq!(
            WebDavConfig::opened_url_before_written_port(&same).unwrap(),
            WebDavConfig::opened_url(&same).unwrap()
        );
    }

    #[test]
    fn standard_ports_omit_port_suffix() {
        let cfg = build("cloud.example.com", Some(443), None);
        assert_eq!(cfg.url, "https://cloud.example.com");
        let cfg = build("intranet.local", Some(80), None);
        assert_eq!(cfg.url, "http://intranet.local");
    }

    #[test]
    fn username_placeholder_is_substituted_in_initial_path() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("tls_mode".to_string(), "https".to_string());
        let cfg = ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::WebDav,
            host: "fie.nl.tab.digital".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: Some("/remote.php/dav/files/{username}".to_string()),
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://fie.nl.tab.digital");
        assert_eq!(
            resolved.initial_path.as_deref(),
            Some("/remote.php/dav/files/alice")
        );
    }

    /// The connect reads the server URL and the start folder from the shared
    /// case table: both filled as the table says, or the profile refused.
    #[test]
    fn the_connect_fills_the_username_from_the_shared_table() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../../src/shared/username-template-cases.json"
        ))
        .unwrap();
        for case in table["cases"].as_array().unwrap() {
            let user = case["user"].as_str().unwrap();
            let cfg = ProviderConfig {
                name: "template".to_string(),
                provider_type: ProviderType::WebDav,
                host: table["urlTemplate"].as_str().unwrap().to_string(),
                port: Some(443),
                username: Some(user.to_string()),
                password: Some("p".to_string()),
                initial_path: Some(table["pathTemplate"].as_str().unwrap().to_string()),
                extra: std::collections::HashMap::new(),
            };
            let resolved = WebDavConfig::from_provider_config(&cfg).ok();
            match (case["url"].as_str(), case["path"].as_str()) {
                (Some(url), Some(path)) => {
                    let resolved = resolved.unwrap_or_else(|| panic!("{user:?} refused"));
                    assert_eq!(resolved.url, url, "{user:?}");
                    assert_eq!(resolved.initial_path.as_deref(), Some(path), "{user:?}");
                }
                _ => assert!(resolved.is_none(), "{user:?} must be refused"),
            }
        }
    }

    /// A user name that cannot fill a folder template (a directory login such
    /// as `DOMAIN\alice`) is refused with the way out in the message, and the
    /// way out works: the same folder written in full, without the
    /// placeholder, connects.
    #[test]
    fn a_folder_written_in_full_takes_a_user_name_the_template_refuses() {
        let cfg = |initial_path: &str| ProviderConfig {
            name: "nextcloud".to_string(),
            provider_type: ProviderType::WebDav,
            host: "https://cloud.example.test".to_string(),
            port: Some(443),
            username: Some("DOMAIN\\alice".to_string()),
            password: Some("p".to_string()),
            initial_path: Some(initial_path.to_string()),
            extra: std::collections::HashMap::new(),
        };
        let refused = WebDavConfig::from_provider_config(&cfg("/remote.php/dav/files/{username}/"))
            .expect_err("a template the user name cannot fill is refused")
            .to_string();
        assert!(
            refused.contains("cannot be used in a folder path"),
            "{refused}"
        );
        assert!(
            refused.contains("enter the folder path in full"),
            "{refused}"
        );
        let full = WebDavConfig::from_provider_config(&cfg("/remote.php/dav/files/DOMAIN\\alice/"))
            .expect("a folder written in full connects");
        assert_eq!(
            full.initial_path.as_deref(),
            Some("/remote.php/dav/files/DOMAIN\\alice/")
        );
    }

    #[test]
    fn username_placeholder_is_substituted_in_url_too() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("tls_mode".to_string(), "https".to_string());
        let cfg = ProviderConfig {
            name: "cloudme".to_string(),
            provider_type: ProviderType::WebDav,
            host: "https://webdav.cloudme.com/{username}".to_string(),
            port: Some(443),
            username: Some("bob".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://webdav.cloudme.com/bob");
        assert!(resolved.initial_path.is_none());
    }

    #[test]
    fn provider_id_is_forwarded_from_extra() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("provider_id".to_string(), "nextcloud".to_string());
        let cfg = ProviderConfig {
            name: "nextcloud".to_string(),
            provider_type: ProviderType::WebDav,
            host: "https://cloud.lab.example.test".to_string(),
            port: Some(443),
            username: Some("admin".to_string()),
            password: Some("p".to_string()),
            initial_path: Some("/remote.php/dav/files/admin".to_string()),
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.provider_id.as_deref(), Some("nextcloud"));
    }

    #[test]
    fn initial_path_without_placeholder_is_unchanged() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("tls_mode".to_string(), "https".to_string());
        let cfg = ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::WebDav,
            host: "cloud.example.com".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: Some("/Documents".to_string()),
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.initial_path.as_deref(), Some("/Documents"));
    }

    #[test]
    fn extra_base_path_is_appended_when_host_has_no_path() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("base_path".to_string(), "/dav/alice/".to_string());
        let cfg = ProviderConfig {
            name: "ltc".to_string(),
            provider_type: ProviderType::WebDav,
            host: "lifetimecloud.me".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://lifetimecloud.me/dav/alice/");
    }

    #[test]
    fn camel_case_base_path_is_honored_and_substitutes_username() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("basePath".to_string(), "/dav/{username}/".to_string());
        let cfg = ProviderConfig {
            name: "ltc-template".to_string(),
            provider_type: ProviderType::WebDav,
            host: "lifetimecloud.me".to_string(),
            port: Some(8443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://lifetimecloud.me:8443/dav/alice/");
    }

    #[test]
    fn username_expansion_handles_special_chars_and_rejects_unsafe_values() {
        let make_cfg = |host: &str, base_path: Option<&str>, user: &str| {
            let mut extra = std::collections::HashMap::new();
            extra.insert("tls_mode".to_string(), "https".to_string());
            if let Some(bp) = base_path {
                extra.insert("basePath".to_string(), bp.to_string());
            }
            ProviderConfig {
                name: "u-test".to_string(),
                provider_type: ProviderType::WebDav,
                host: host.to_string(),
                port: Some(443),
                username: Some(user.to_string()),
                password: Some("p".to_string()),
                initial_path: None,
                extra,
            }
        };

        // 1. Host URL carrying `{username}` in path segment, with and without `?query`.
        for suffix in ["", "?view=1"] {
            let tpl = format!("https://webdav.cloudme.com/{{username}}{suffix}");
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(&tpl, None, "a b"))
                    .unwrap()
                    .url,
                format!("https://webdav.cloudme.com/a%20b{suffix}")
            );
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(&tpl, None, "x?y"))
                    .unwrap()
                    .url,
                format!("https://webdav.cloudme.com/x%3Fy{suffix}")
            );
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(&tpl, None, "x#y"))
                    .unwrap()
                    .url,
                format!("https://webdav.cloudme.com/x%23y{suffix}")
            );
            // A `/` stays inside its segment, encoded (the shared helper's
            // rule, pinned on the wire by `a_username_template_reaches_the_server_encoded_exactly_once`).
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(&tpl, None, "a/b"))
                    .unwrap()
                    .url,
                format!("https://webdav.cloudme.com/a%2Fb{suffix}")
            );
            for bad in ["..", ".", ""] {
                assert!(
                    WebDavConfig::from_provider_config(&make_cfg(&tpl, None, bad)).is_err(),
                    "expected `{bad}` to fail in `{tpl}`"
                );
            }
        }

        // 2. Host carrying `{username}` in hostname label, with and without `?query`.
        for suffix in ["", "?view=1"] {
            let tpl = format!("https://{{username}}.example.com{suffix}");
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(&tpl, None, "alice"))
                    .unwrap()
                    .url,
                format!("https://alice.example.com{suffix}")
            );
            for bad in ["a b", "a/b", "x?y", "x#y", "..", ""] {
                assert!(
                    WebDavConfig::from_provider_config(&make_cfg(&tpl, None, bad)).is_err(),
                    "expected `{bad}` to fail in host label `{tpl}`"
                );
            }
        }

        // 3. `basePath` carrying `{username}`, with and without `?query` on host.
        for (host, suffix) in [
            ("lifetimecloud.me", ""),
            ("https://lifetimecloud.me?view=1", "?view=1"),
        ] {
            let bp = "/dav/{username}/";
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(host, Some(bp), "a b"))
                    .unwrap()
                    .url,
                format!("https://lifetimecloud.me/dav/a%20b/{suffix}")
            );
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(host, Some(bp), "x?y"))
                    .unwrap()
                    .url,
                format!("https://lifetimecloud.me/dav/x%3Fy/{suffix}")
            );
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(host, Some(bp), "x#y"))
                    .unwrap()
                    .url,
                format!("https://lifetimecloud.me/dav/x%23y/{suffix}")
            );
            assert_eq!(
                WebDavConfig::from_provider_config(&make_cfg(host, Some(bp), "a/b"))
                    .unwrap()
                    .url,
                format!("https://lifetimecloud.me/dav/a%2Fb/{suffix}")
            );
            for bad in ["..", ".", ""] {
                assert!(
                    WebDavConfig::from_provider_config(&make_cfg(host, Some(bp), bad)).is_err(),
                    "expected `{bad}` to fail in basePath with host `{host}`"
                );
            }
        }

        // 4. `{username}` in `initial_path` rejects blank / traversal / slash and avoids double-encoding.
        let mut space_cfg = make_cfg("https://cloud.example.com", None, "a b");
        space_cfg.initial_path = Some("/remote.php/dav/files/{username}".to_string());
        assert_eq!(
            WebDavConfig::from_provider_config(&space_cfg)
                .unwrap()
                .initial_path
                .as_deref(),
            Some("/remote.php/dav/files/a b")
        );
        for bad in ["a/b", "..", ""] {
            let mut bad_cfg = make_cfg("https://cloud.example.com", None, bad);
            bad_cfg.initial_path = Some("/remote.php/dav/files/{username}".to_string());
            assert!(WebDavConfig::from_provider_config(&bad_cfg).is_err());
        }
    }

    fn puter_cfg(host: &str, user: &str, provider_key: &str) -> ProviderConfig {
        let mut extra = std::collections::HashMap::new();
        extra.insert("tls_mode".to_string(), "https".to_string());
        extra.insert(provider_key.to_string(), "puter-webdav".to_string());
        ProviderConfig {
            name: "puter".to_string(),
            provider_type: ProviderType::WebDav,
            host: host.to_string(),
            port: Some(443),
            username: Some(user.to_string()),
            password: Some("api-token".to_string()),
            initial_path: None,
            extra,
        }
    }

    #[test]
    fn puter_account_names_the_root_and_the_wire_user_is_token() {
        let cfg = puter_cfg("https://dav.puter.com/{username}", "AeroFTP", "provider_id");
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://dav.puter.com/AeroFTP");
        assert_eq!(resolved.username, "-token");
    }

    #[test]
    fn puter_legacy_token_profile_with_account_endpoint_is_unchanged() {
        let cfg = puter_cfg("https://dav.puter.com/AeroFTP", "-token", "provider_id");
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://dav.puter.com/AeroFTP");
        assert_eq!(resolved.username, "-token");
    }

    #[test]
    fn puter_email_is_refused_with_a_clear_message() {
        let cfg = puter_cfg(
            "https://dav.puter.com/{username}",
            "aeroftp@example.com",
            "provider_id",
        );
        match WebDavConfig::from_provider_config(&cfg) {
            Err(ProviderError::InvalidConfig(msg)) => {
                assert!(
                    msg.contains("not your email address"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    #[test]
    fn other_webdav_presets_keep_their_username() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("tls_mode".to_string(), "https".to_string());
        extra.insert("provider_id".to_string(), "lifetimecloud".to_string());
        let cfg = ProviderConfig {
            name: "ltc".to_string(),
            provider_type: ProviderType::WebDav,
            host: "lifetimecloud.me".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.username, "alice");
    }

    #[test]
    fn puter_camel_case_provider_id_extra_key_also_applies() {
        let cfg = puter_cfg("https://dav.puter.com/{username}", "AeroFTP", "providerId");
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://dav.puter.com/AeroFTP");
        assert_eq!(resolved.username, "-token");
    }

    #[test]
    fn root_or_absent_base_path_leaves_bare_url_untouched_for_nextcloud_autodetect() {
        let bare = build("nc.example.test", Some(443), Some("https"));
        assert_eq!(bare.url, "https://nc.example.test");

        let mut extra = std::collections::HashMap::new();
        extra.insert("base_path".to_string(), "/".to_string());
        let cfg = ProviderConfig {
            name: "nc-root".to_string(),
            provider_type: ProviderType::WebDav,
            host: "nc.example.test".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://nc.example.test");
    }

    #[test]
    fn host_with_path_stays_unchanged_even_when_base_path_is_also_present() {
        let solo = build(
            "https://dav.example.test/custom/root/",
            Some(443),
            Some("https"),
        );
        assert_eq!(solo.url, "https://dav.example.test/custom/root/");

        let mut extra = std::collections::HashMap::new();
        extra.insert("base_path".to_string(), "/dav/alice/".to_string());
        let cfg = ProviderConfig {
            name: "both".to_string(),
            provider_type: ProviderType::WebDav,
            host: "https://dav.example.test/custom/root/".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://dav.example.test/custom/root/");
    }

    #[test]
    fn trailing_space_in_base_path_is_preserved_verbatim() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("base_path".to_string(), "/dav/alice ".to_string());
        let cfg = ProviderConfig {
            name: "ltc-space".to_string(),
            provider_type: ProviderType::WebDav,
            host: "lifetimecloud.me".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(resolved.url, "https://lifetimecloud.me/dav/alice ");

        let mut blank_extra = std::collections::HashMap::new();
        blank_extra.insert("base_path".to_string(), "   ".to_string());
        let blank_cfg = ProviderConfig {
            name: "ltc-blank".to_string(),
            provider_type: ProviderType::WebDav,
            host: "lifetimecloud.me".to_string(),
            port: Some(443),
            username: Some("alice".to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra: blank_extra,
        };
        let blank_resolved = WebDavConfig::from_provider_config(&blank_cfg).unwrap();
        assert_eq!(blank_resolved.url, "https://lifetimecloud.me");
    }

    #[test]
    fn uppercase_and_webdav_scheme_host_prefixes_preserve_path_over_base_path() {
        for (raw, expected) in [
            (
                "HTTPS://dav.example.test/custom/",
                "https://dav.example.test/custom/",
            ),
            (
                "HTTP://dav.example.test:8080/dav",
                "http://dav.example.test:8080/dav",
            ),
            (
                "webdavs://dav.example.test/share",
                "https://dav.example.test/share",
            ),
            (
                "webdav://dav.example.test:8080/share",
                "http://dav.example.test:8080/share",
            ),
        ] {
            let mut extra = std::collections::HashMap::new();
            extra.insert("base_path".to_string(), "/ignored/".to_string());
            let cfg = ProviderConfig {
                name: "scheme-test".to_string(),
                provider_type: ProviderType::WebDav,
                host: raw.to_string(),
                port: Some(443),
                username: Some("alice".to_string()),
                password: Some("p".to_string()),
                initial_path: None,
                extra,
            };
            let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
            assert_eq!(resolved.url, expected);
        }
    }

    #[test]
    fn query_or_fragment_slash_does_not_suppress_base_path_or_corrupt_url() {
        assert!(!webdav_host_has_own_path(
            "https://cloud.example.test?view=1/a"
        ));
        assert!(!webdav_host_has_own_path(
            "https://cloud.example.test#frag/x"
        ));
        assert!(webdav_host_has_own_path(
            "https://cloud.example.test/dav?view=1"
        ));

        for (raw_host, base_path, expected) in [
            (
                "https://cloud.example.test?view=1/a",
                "/dav/alice/",
                "https://cloud.example.test/dav/alice/?view=1/a",
            ),
            (
                "https://cloud.example.test?view=1",
                "/dav/{username}/",
                "https://cloud.example.test/dav/alice/?view=1",
            ),
            (
                "https://cloud.example.test#frag/a",
                "/dav/alice/",
                "https://cloud.example.test/dav/alice/#frag/a",
            ),
        ] {
            let mut extra = std::collections::HashMap::new();
            extra.insert("basePath".to_string(), base_path.to_string());
            let cfg = ProviderConfig {
                name: "query-test".to_string(),
                provider_type: ProviderType::WebDav,
                host: raw_host.to_string(),
                port: Some(443),
                username: Some("alice".to_string()),
                password: Some("p".to_string()),
                initial_path: None,
                extra,
            };
            let resolved = WebDavConfig::from_provider_config(&cfg).unwrap();
            assert_eq!(resolved.url, expected, "{raw_host} + {base_path}");
        }
    }
}

/// S3-specific configuration
#[derive(Clone)]
pub struct S3Config {
    /// S3-compatible endpoint URL (empty for AWS S3)
    pub endpoint: Option<String>,
    /// AWS region (e.g., us-east-1)
    pub region: String,
    /// Access key ID
    pub access_key_id: String,
    /// Secret access key (SecretString for memory zeroization)
    pub secret_access_key: secrecy::SecretString,
    /// AWS STS session token for temporary credentials (AssumeRole / SSO /
    /// externally-sourced temp creds). When present, it is emitted as the
    /// `x-amz-security-token` header on every signed request (and as the
    /// `X-Amz-Security-Token` query parameter on presigned URLs). `None` for
    /// long-term IAM user credentials. AWS-only: S3-compatible backends
    /// (MinIO, Wasabi, R2, B2, Filen, ...) have no STS.
    pub session_token: Option<secrecy::SecretString>,
    /// ARN of an IAM role to assume via AWS STS `AssumeRole`. When present,
    /// `connect()` exchanges the long-term access key / secret above for
    /// temporary credentials scoped to this role (the data plane then signs
    /// with those + the returned session token). `None` uses the base
    /// credentials directly. AWS-only, like `session_token`.
    pub role_arn: Option<String>,
    /// `ExternalId` passed to `AssumeRole` for cross-account confused-deputy
    /// protection. Only meaningful when `role_arn` is set.
    pub role_external_id: Option<String>,
    /// Caller-chosen `RoleSessionName` (audit label). Defaults to
    /// `aeroftp-session` when absent. Only meaningful when `role_arn` is set.
    pub role_session_name: Option<String>,
    /// Requested credential lifetime in seconds (900..=43200). `None` lets AWS
    /// apply the role's default. Only meaningful when `role_arn` is set.
    pub role_duration_seconds: Option<u32>,
    /// Serial number / ARN of the MFA device required by the role's trust
    /// policy. Persisted (it is an identifier, not a secret). Only meaningful
    /// when `role_arn` is set.
    pub role_mfa_serial: Option<String>,
    /// One-time MFA token code for the FIRST `AssumeRole` only. Supplied at
    /// connect time and never persisted: an MFA TOTP code cannot be replayed,
    /// so a later refresh has no fresh code and surfaces a reconnect error
    /// instead. Only meaningful when `role_mfa_serial` is set.
    pub role_mfa_token_code: Option<secrecy::SecretString>,
    /// Bucket name
    pub bucket: String,
    /// Path prefix within bucket
    pub prefix: Option<String>,
    /// Use path-style addressing (for MinIO, etc.)
    pub path_style: bool,
    /// Default storage class for uploads (e.g., STANDARD, STANDARD_IA, GLACIER_IR)
    pub storage_class: Option<String>,
    /// Server-side encryption mode (AES256 = SSE-S3, aws:kms = SSE-KMS)
    pub sse_mode: Option<String>,
    /// KMS key ID for SSE-KMS (optional, uses default AWS-managed key if absent)
    pub sse_kms_key_id: Option<String>,
    /// Whether to verify TLS certificates (default: true). Set to false for self-signed
    /// certs, e.g. local-loopback bridges like Filen Desktop S3 over HTTPS.
    pub verify_cert: bool,
    /// Per-profile consent to an `http://` endpoint that is NOT on this machine.
    ///
    /// SigV4 authenticates a request, it does not encrypt it: over cleartext the
    /// `Authorization` header and every object byte are readable by anything on
    /// the path. A loopback endpoint has no path to observe and needs no
    /// consent, so this only governs endpoints that reach a network. Mirrors
    /// Swift's `allow_cleartext_storage_endpoint`, and like that one it is read
    /// from the profile, so the CLI, the MCP pool and the schedulers carry it
    /// without a form.
    pub allow_cleartext_endpoint: bool,
    /// When true, `mkdir` does not PUT a zero-byte `key/` directory marker.
    ///
    /// Filen Desktop 3.x serves the bucket with `rclone serve s3`, which stores
    /// that PUT as a zero-byte file and then answers 500 for anything created
    /// inside it. A key uploaded under the prefix creates the folders, so the
    /// preset does not write the marker. An empty folder is not persisted until
    /// something is uploaded into it. True for `filen-desktop-s3`, and when
    /// `extra["s3_dir_markers"]` is `false`. An explicit `true` writes markers
    /// even on that preset.
    pub skip_dir_markers: bool,
    /// The `filen-desktop-s3` preset: the endpoint is Filen Desktop's local
    /// `rclone serve s3`, which answers from its own cache and sends uploads
    /// on to Filen afterwards, so a benchmark measures the bridge, not Filen.
    pub filen_desktop_bridge: bool,
}

/// The access key id is redacted next to the secret ones: a Telnyx profile
/// signs with its account API key there. Every field is named, so a new one
/// does not compile until it is placed here.
impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            endpoint,
            region,
            access_key_id: _,
            secret_access_key,
            session_token,
            role_arn,
            role_external_id,
            role_session_name,
            role_duration_seconds,
            role_mfa_serial,
            role_mfa_token_code,
            bucket,
            prefix,
            path_style,
            storage_class,
            sse_mode,
            sse_kms_key_id,
            verify_cert,
            allow_cleartext_endpoint,
            skip_dir_markers,
            filen_desktop_bridge,
        } = self;
        f.debug_struct("S3Config")
            .field("endpoint", endpoint)
            .field("region", region)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", secret_access_key)
            .field("session_token", session_token)
            .field("role_arn", role_arn)
            .field("role_external_id", role_external_id)
            .field("role_session_name", role_session_name)
            .field("role_duration_seconds", role_duration_seconds)
            .field("role_mfa_serial", role_mfa_serial)
            .field("role_mfa_token_code", role_mfa_token_code)
            .field("bucket", bucket)
            .field("prefix", prefix)
            .field("path_style", path_style)
            .field("storage_class", storage_class)
            .field("sse_mode", sse_mode)
            .field("sse_kms_key_id", sse_kms_key_id)
            .field("verify_cert", verify_cert)
            .field("allow_cleartext_endpoint", allow_cleartext_endpoint)
            .field("skip_dir_markers", skip_dir_markers)
            .field("filen_desktop_bridge", filen_desktop_bridge)
            .finish()
    }
}

/// Which MEGA S4 zone an endpoint host belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MegaS4Zone {
    /// `*.megas4.com`. Endpoints published 25 September 2026.
    Current,
    /// `*.s4.mega.io`. Still resolved. Saved profiles stay on this host.
    Legacy,
}

/// Host boundary for MEGA S4, same shape as the Filebase check.
/// Matches the service host and a virtual-hosted bucket subdomain.
/// Rejects `s4.mega.io.example`, `notmegas4.com` and `nots4.mega.io`.
pub(crate) fn mega_s4_zone(endpoint: &str) -> Option<MegaS4Zone> {
    let host = url::Url::parse(endpoint)
        .ok()
        .or_else(|| url::Url::parse(&format!("https://{endpoint}")).ok())
        .and_then(|parsed| parsed.host_str().map(|host| host.to_ascii_lowercase()))?;
    if host == "megas4.com" || host.ends_with(".megas4.com") {
        Some(MegaS4Zone::Current)
    } else if host == "s4.mega.io" || host.ends_with(".s4.mega.io") {
        Some(MegaS4Zone::Legacy)
    } else {
        None
    }
}

fn mega_s4_regions(zone: MegaS4Zone) -> &'static [&'static str] {
    match zone {
        MegaS4Zone::Legacy => &["eu-central-1", "eu-central-2", "ca-central-1", "ca-west-1"],
        MegaS4Zone::Current => &[
            "eu-amsterdam-1",
            "eu-amsterdam-2",
            "eu-luxembourg-1",
            "eu-luxembourg-2",
            "eu-paris-1",
            "eu-paris-2",
            "eu-barcelona-1",
            "eu-barcelona-2",
            "ca-montreal-1",
            "ca-montreal-2",
            "ca-vancouver-1",
            "ca-vancouver-2",
            "ap-tokyo-1",
            "ap-tokyo-2",
        ],
    }
}

impl S3Config {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let bucket = config
            .extra
            .get("bucket")
            .ok_or_else(|| ProviderError::InvalidConfig("S3 bucket name is required".to_string()))?
            .trim()
            .to_string();

        let region = config
            .extra
            .get("region")
            .cloned()
            .unwrap_or_else(|| "us-east-1".to_string())
            .trim()
            .to_string();

        let (endpoint, path_style) = s3_endpoint_and_path_style(config);
        if endpoint.is_none() {
            refuse_s3_preset_without_endpoint(config)?;
        }
        if let Some(zone) = endpoint.as_deref().and_then(mega_s4_zone) {
            let allowed = mega_s4_regions(zone);
            if !allowed.contains(&region.as_str()) {
                return Err(ProviderError::InvalidConfig(format!(
                    "Invalid MEGA S4 region '{}'. Supported regions: {}",
                    region,
                    allowed.join(", ")
                )));
            }
        }

        let storage_class = config
            .extra
            .get("storage_class")
            .cloned()
            .filter(|s| !s.is_empty());
        let sse_mode = config
            .extra
            .get("sse_mode")
            .cloned()
            .filter(|s| !s.is_empty());
        let sse_kms_key_id = config
            .extra
            .get("sse_kms_key_id")
            .cloned()
            .filter(|s| !s.is_empty());

        let verify_cert = config
            .extra
            .get("verify_cert")
            .map(|v| v != "false")
            .unwrap_or(true);

        let allow_cleartext_endpoint = s3_cleartext_allowed(&config.extra);

        let skip_dir_markers = s3_skip_dir_markers(config);
        let filen_desktop_bridge = s3_provider_id(config) == Some("filen-desktop-s3");

        let session_token = config
            .extra
            .get("session_token")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| secrecy::SecretString::from(s.to_string()));

        // STS AssumeRole (Fase 2): trimmed, blank-as-absent.
        let trimmed_extra = |key: &str| {
            config
                .extra
                .get(key)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let role_arn = trimmed_extra("role_arn");
        let role_external_id = trimmed_extra("role_external_id");
        let role_session_name = trimmed_extra("role_session_name");
        let role_duration_seconds = trimmed_extra("role_duration_seconds")
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|d| (900..=43_200).contains(d));
        let role_mfa_serial = trimmed_extra("role_mfa_serial");
        // One-time MFA code: wrapped in SecretString, never persisted by the
        // GUI (stripped before save, mirroring the Filen 2FA code path).
        let role_mfa_token_code = config
            .extra
            .get("role_mfa_token_code")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| secrecy::SecretString::from(s.to_string()));

        let (access_key_id, secret_access_key) = s3_access_key_pair(config, endpoint.as_deref())?;

        Ok(Self {
            endpoint,
            region,
            access_key_id,
            secret_access_key,
            session_token,
            role_arn,
            role_external_id,
            role_session_name,
            role_duration_seconds,
            role_mfa_serial,
            role_mfa_token_code,
            bucket,
            prefix: config.initial_path.clone(),
            path_style,
            storage_class,
            sse_mode,
            sse_kms_key_id,
            verify_cert,
            allow_cleartext_endpoint,
            skip_dir_markers,
            filen_desktop_bridge,
        })
    }

    /// False when this profile must not write a `key/` directory marker.
    pub(crate) fn needs_dir_marker(&self) -> bool {
        !self.skip_dir_markers
    }
}

/// Placeholder secret sent for a Telnyx profile. Telnyx checks only the access
/// key id and ignores the secret and the signature.
pub const TELNYX_PLACEHOLDER_SECRET: &str = "telnyx";

/// The access key id and secret the S3 client signs with.
///
/// Telnyx authenticates with the account API key as the access key id: see
/// [`crate::bridge_shared::telnyx_api_key`] for where a profile keeps it.
/// Every other provider signs with `username` / `password` as stored.
///
/// `endpoint` is the address the requests go to, and it alone says whether the
/// account is a Telnyx one: the same lookup refuses share links and redacts
/// the key ([`super::s3_vendor_limits`]). The preset with another address is
/// refused, since the key would go there in every request, unprotected.
fn s3_access_key_pair(
    config: &ProviderConfig,
    endpoint: Option<&str>,
) -> Result<(String, secrecy::SecretString), ProviderError> {
    if super::s3_vendor_limits::S3VendorLimits::for_endpoint(endpoint).access_key_is_secret {
        let api_key = crate::bridge_shared::telnyx_api_key(
            config.username.as_deref().unwrap_or_default(),
            config.password.as_deref(),
        )
        .unwrap_or_default()
        .to_string();
        return Ok((
            api_key,
            secrecy::SecretString::from(TELNYX_PLACEHOLDER_SECRET.to_string()),
        ));
    }
    if s3_provider_id(config).map(crate::connection_manifest::canonical_preset_id)
        == Some(crate::bridge_shared::TELNYX_PROVIDER_ID)
    {
        return Err(ProviderError::InvalidConfig(
            "This Telnyx profile has an endpoint outside telnyxcloudstorage.com, and its API key \
             is sent only to Telnyx. Restore the Telnyx endpoint, or use a Custom S3 profile for \
             another service."
                .to_string(),
        ));
    }
    Ok((
        config.username.clone().unwrap_or_default(),
        secrecy::SecretString::from(config.password.clone().unwrap_or_default()),
    ))
}

/// Preset id as each surface writes it. The GUI and `apply_profile_options`
/// store `provider_id`. The WebDAV config also accepts `providerId` and
/// `_aeroftp_provider_id`. S3 preset defaults stamp `_aeroftp_s3_provider_id`.
fn s3_provider_id(config: &ProviderConfig) -> Option<&str> {
    // Trim each key before falling through. A blank `provider_id` used to win
    // the `or_else` chain and hide a later `filen-desktop-s3`, so mkdir wrote
    // the marker this preset must not write.
    [
        "provider_id",
        "providerId",
        super::mega_df::PROVIDER_ID_META_KEY,
        "_aeroftp_s3_provider_id",
    ]
    .into_iter()
    .find_map(|key| {
        config
            .extra
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    })
}

/// Refuses a service preset (Neon, MinIO, Storj, ...) that reached the config
/// with no endpoint. `S3Provider::endpoint` would build Amazon's host from the
/// region, so a bucket Fetch on a Neon form with the endpoint still empty was
/// signed with the Neon key, sent to Amazon, and answered with Amazon's
/// `InvalidAccessKeyId`. Checked here, where every surface builds its config,
/// so nothing is signed for connect, Fetch, the CLI, the MCP or a sync.
pub(crate) fn refuse_s3_preset_without_endpoint(
    config: &ProviderConfig,
) -> Result<(), ProviderError> {
    match s3_provider_id(config).and_then(s3_preset_without_endpoint_reason) {
        Some(reason) => Err(ProviderError::InvalidConfig(reason)),
        None => Ok(()),
    }
}

/// Why an S3 profile on this preset cannot go anywhere without an endpoint, or
/// `None` where Amazon's own host is the right answer (Amazon S3, the generic
/// tile, no preset). One reason for the connection and for every profile
/// export: an exported entry with no endpoint would send this service's key to
/// Amazon from the other tool.
pub(crate) fn s3_preset_without_endpoint_reason(provider_id: &str) -> Option<String> {
    let preset = crate::connection_manifest::preset(provider_id)
        .filter(|_| crate::connection_manifest::s3_preset_needs_endpoint(provider_id))?;
    let takes_account_id = preset
        .defaults
        .get("endpointTemplate")
        .and_then(|template| template.as_str())
        .is_some_and(|template| template.contains("{accountId}"));
    let field = if takes_account_id {
        "Account ID"
    } else {
        "Endpoint"
    };
    Some(format!(
        "S3 endpoint required: this {} profile has no endpoint, so there is no server to ask. \
         Fill in the {field} field.",
        preset.id
    ))
}

/// Whether `mkdir` should skip the zero-byte `key/` directory marker.
///
/// An explicit `s3_dir_markers` wins: `false` skips the marker on any preset
/// (a profile pointed at `rclone serve s3`), `true` writes it even on Filen
/// Desktop. Otherwise only the `filen-desktop-s3` preset skips it.
fn s3_skip_dir_markers(config: &ProviderConfig) -> bool {
    if let Some(raw) = config.extra.get("s3_dir_markers") {
        let raw = raw.trim().to_ascii_lowercase();
        match raw.as_str() {
            "false" | "0" | "no" => return true,
            "true" | "1" | "yes" => return false,
            _ => {}
        }
    }
    s3_provider_id(config) == Some("filen-desktop-s3")
}

/// Missing or unrecognized values never grant consent, including on export.
pub(crate) fn s3_cleartext_allowed(extra: &std::collections::HashMap<String, String>) -> bool {
    extra
        .get("allow_cleartext_endpoint")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// The endpoint URL an S3 connection uses (`None` = AWS) and whether it
/// addresses buckets path-style.
///
/// Split out of `S3Config::from_provider_config` so the profile exporters
/// (`bridge_shared::resolve_export_endpoint`) read the address through the
/// same rules the connection does, instead of rebuilding it from `host`.
pub(crate) fn s3_endpoint_and_path_style(config: &ProviderConfig) -> (Option<String>, bool) {
    let explicit_endpoint = config
        .extra
        .get("endpoint")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let endpoint_raw = explicit_endpoint.or_else(|| {
        // Blank after trimming is no host: it used to become the endpoint "".
        let host = config.host.trim();
        (!host.is_empty() && host != "s3.amazonaws.com").then(|| host.to_string())
    });
    // Only whether each field is set: a server field or an explicit endpoint
    // can carry a connection-string parameter, which must stay out of the log.
    tracing::debug!(
        "S3Config: host_set={}, port={:?}, explicit_endpoint_set={}",
        !config.host.trim().is_empty(),
        config.port,
        config
            .extra
            .get("endpoint")
            .is_some_and(|value| !value.trim().is_empty())
    );
    let endpoint = endpoint_raw.map(|host| normalize_s3_endpoint(&host, config.port));
    let path_style = config
        .extra
        .get("path_style")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(endpoint.is_some()); // Default to path style for custom endpoints
    (endpoint, path_style)
}

fn normalize_s3_endpoint(endpoint: &str, configured_port: Option<u16>) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');

    // A scheme is case-insensitive (RFC 3986): `HTTPS://host` is a URL, not
    // a host named `https` with a path (review R11 on #1712).
    let written_scheme = trimmed
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    if matches!(written_scheme.as_deref(), Some("http" | "https")) {
        if let Ok(mut url) = url::Url::parse(trimmed) {
            if url.port().is_none() {
                if let Some(port) = configured_port {
                    let default_port = match url.scheme() {
                        "http" => Some(80),
                        "https" => Some(443),
                        _ => None,
                    };
                    if Some(port) != default_port {
                        let _ = url.set_port(Some(port));
                    }
                }
            }
            return url.to_string().trim_end_matches('/').to_string();
        }

        return trimmed.to_string();
    }

    let parsed_authority = url::Url::parse(&format!("http://{trimmed}")).ok();
    let explicit_port = parsed_authority.as_ref().and_then(|url| url.port());
    let host = parsed_authority
        .as_ref()
        .and_then(|url| url.host_str())
        .unwrap_or(trimmed);
    let port = explicit_port.or(configured_port);
    let scheme = infer_s3_endpoint_scheme(host, port);
    let default_port = match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };

    let base = format!("{scheme}://{trimmed}");
    match configured_port {
        Some(port) if explicit_port.is_none() && Some(port) != default_port => {
            // The port belongs to the authority, before any path: appended to
            // `host/path` it would read as part of the path.
            let Ok(mut url) = url::Url::parse(&base) else {
                return format!("{base}:{port}");
            };
            if url.set_port(Some(port)).is_err() {
                return format!("{base}:{port}");
            }
            url.to_string().trim_end_matches('/').to_string()
        }
        _ => base,
    }
}

pub(crate) fn infer_s3_endpoint_scheme(host: &str, port: Option<u16>) -> &'static str {
    match port {
        Some(80) | Some(3900) | Some(9000) | Some(9001) | Some(9002) => "http",
        Some(443) => "https",
        Some(_) if is_loopback_host(host) => "http",
        _ => "https",
    }
}

fn is_loopback_host(host: &str) -> bool {
    // On the parsed address: `127.evil.com` is not loopback (#1506 Requested 188).
    let Some(host) = crate::util::endpoint::endpoint_host(host) else {
        return false;
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// SFTP-specific configuration
#[derive(Debug, Clone)]
pub struct SftpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Password authentication (optional if using key)
    pub password: Option<secrecy::SecretString>,
    /// Path to private key file (e.g., ~/.ssh/id_rsa)
    pub private_key_path: Option<String>,
    /// Passphrase for encrypted private key
    pub key_passphrase: Option<secrecy::SecretString>,
    /// Initial directory to navigate to
    pub initial_path: Option<String>,
    /// Connection timeout in seconds
    pub timeout_secs: u64,
    /// CLI mode: auto-accept unknown host keys and save to known_hosts
    pub trust_unknown_hosts: bool,
}

impl SftpConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let username = config.username.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("Username required for SFTP".to_string())
        })?;

        let private_key_path = config.extra.get("private_key_path").cloned();
        let key_passphrase = config
            .extra
            .get("key_passphrase")
            .map(|v| secrecy::SecretString::from(v.clone()));

        let timeout_secs = config
            .extra
            .get("timeout")
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);

        let trust_unknown_hosts = config
            .extra
            .get("trust_unknown_hosts")
            .map(|v| v == "true")
            .unwrap_or(false);

        Ok(Self {
            host: config.host.clone(),
            port: config.effective_port(),
            username,
            password: config.password.clone().map(secrecy::SecretString::from),
            private_key_path,
            key_passphrase,
            initial_path: config.initial_path.clone(),
            timeout_secs,
            trust_unknown_hosts,
        })
    }
}

/// MEGA configuration
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MegaConnectionMode {
    Native,
    #[default]
    MegaCmd,
}

#[derive(Debug, Clone)]
pub struct MegaConfig {
    pub email: String,
    pub password: secrecy::SecretString,
    /// 6-digit TOTP for accounts with two-factor authentication enabled.
    /// MEGA's `us` (login) command accepts an optional `mfa` field; we forward
    /// it when set and let the server reject with E_MFAREQUIRED / E_FAILED if
    /// the code is missing or wrong. Single-use, never persisted in profile
    /// options after a successful connect.
    pub two_factor_code: Option<String>,
    /// Persisted base32 TOTP secret. When present, MEGA's `connect()` derives
    /// the current 6-digit code via `totp_helper::generate_totp_code` and
    /// forwards it as `mfa`. Removes the manual prompt on every reconnect.
    pub totp_secret: Option<secrecy::SecretString>,
    /// Whether to save session for reconnection (used in future session persistence)
    #[allow(dead_code)]
    pub save_session: bool,
    pub logout_on_disconnect: Option<bool>,
    pub connection_mode: MegaConnectionMode,
}

impl MegaConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let email = config
            .username
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("Email required for MEGA".to_string()))?;

        let password = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("Password required for MEGA".to_string())
        })?;

        let save_session = config
            .extra
            .get("save_session")
            .map(|v| v == "true")
            .unwrap_or(true);

        let logout_on_disconnect = config
            .extra
            .get("logout_on_disconnect")
            .map(|v| v == "true");

        // Compatibility fallback: profiles created before the MEGA backend selector
        // should continue using MEGAcmd until the native path is fully implemented.
        let connection_mode = match config
            .extra
            .get("mega_mode")
            .or_else(|| config.extra.get("connection_mode"))
            .map(String::as_str)
        {
            Some("native") => MegaConnectionMode::Native,
            Some("megacmd") => MegaConnectionMode::MegaCmd,
            Some(other) => {
                return Err(ProviderError::InvalidConfig(format!(
                    "Invalid MEGA connection mode: {}",
                    other
                )));
            }
            None => MegaConnectionMode::MegaCmd,
        };

        let two_factor_code = config
            .extra
            .get("two_factor_code")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let totp_secret = config
            .extra
            .get("totp_secret")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(secrecy::SecretString::from);

        Ok(Self {
            email,
            password: password.into(),
            two_factor_code,
            totp_secret,
            save_session,
            logout_on_disconnect,
            connection_mode,
        })
    }
}

/// Box configuration
#[derive(Debug, Clone)]
pub struct BoxConfig {
    pub client_id: String,
    pub client_secret: String,
}

impl BoxConfig {
    pub fn new(client_id: &str, client_secret: &str) -> Self {
        Self {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
        }
    }

    #[allow(dead_code)]
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let client_id = config
            .extra
            .get("client_id")
            .ok_or_else(|| ProviderError::InvalidConfig("Missing client_id for Box".to_string()))?;
        let client_secret = config.extra.get("client_secret").ok_or_else(|| {
            ProviderError::InvalidConfig("Missing client_secret for Box".to_string())
        })?;
        Ok(Self::new(client_id, client_secret))
    }
}

/// pCloud configuration
#[derive(Debug, Clone)]
pub struct PCloudConfig {
    pub client_id: String,
    pub client_secret: String,
    /// API region: "us" or "eu"
    pub region: String,
}

impl PCloudConfig {
    pub fn new(client_id: &str, client_secret: &str, region: &str) -> Self {
        Self {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            region: region.to_string(),
        }
    }

    #[allow(dead_code)]
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let client_id = config.extra.get("client_id").ok_or_else(|| {
            ProviderError::InvalidConfig("Missing client_id for pCloud".to_string())
        })?;
        let client_secret = config.extra.get("client_secret").ok_or_else(|| {
            ProviderError::InvalidConfig("Missing client_secret for pCloud".to_string())
        })?;
        let region = config
            .extra
            .get("region")
            .cloned()
            .unwrap_or_else(|| "us".to_string());
        Ok(Self::new(client_id, client_secret, &region))
    }

    /// Get the API base URL for this region
    pub fn api_base(&self) -> &str {
        if self.region == "eu" {
            "https://eapi.pcloud.com"
        } else {
            "https://api.pcloud.com"
        }
    }
}

/// Azure Blob Storage configuration
#[derive(Debug, Clone)]
pub struct AzureConfig {
    /// Storage account name
    pub account_name: String,
    /// Shared Key for HMAC signing (SecretString for memory zeroization)
    pub access_key: secrecy::SecretString,
    /// Container name
    pub container: String,
    /// Optional SAS token (alternative to access_key)
    pub sas_token: Option<secrecy::SecretString>,
    /// Custom endpoint (for Azure Stack, Azurite emulator, etc.)
    pub endpoint: Option<String>,
}

impl AzureConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let account_name = config
            .extra
            .get("account_name")
            .or(config.username.as_ref())
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Account name required for Azure".to_string())
            })?
            .clone();
        let access_key: secrecy::SecretString = config
            .extra
            .get("access_key")
            .or(config.password.as_ref())
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Access key required for Azure".to_string())
            })?
            .clone()
            .into();
        let container = config
            .extra
            .get("container")
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Container name required for Azure".to_string())
            })?
            .clone();
        let sas_token: Option<secrecy::SecretString> =
            config.extra.get("sas_token").map(|s| s.clone().into());
        // Host may arrive as ":443" when the endpoint field is empty but port is set
        let clean_host = config.host.split(':').next().unwrap_or("").trim();
        let endpoint = if clean_host.is_empty() || clean_host == "blob.core.windows.net" {
            None
        } else {
            Some(config.host.clone())
        };
        Ok(Self {
            account_name,
            access_key,
            container,
            sas_token,
            endpoint,
        })
    }

    /// Get the blob service endpoint URL
    pub fn blob_endpoint(&self) -> String {
        if let Some(ref ep) = self.endpoint {
            // Ensure custom endpoint has a scheme
            if ep.starts_with("http://") || ep.starts_with("https://") {
                ep.clone()
            } else {
                format!("https://{}", ep)
            }
        } else {
            format!("https://{}.blob.core.windows.net", self.account_name)
        }
    }
}

/// Filen configuration
#[derive(Debug, Clone)]
pub struct FilenConfig {
    pub email: String,
    pub password: secrecy::SecretString,
    /// Single-use 6-digit TOTP code typed by the user at connection time.
    /// Mutually exclusive with `totp_secret`: when both are present we prefer
    /// the secret because it lets us re-derive a fresh code on every connect.
    pub two_factor_code: Option<String>,
    /// Persisted base32 TOTP secret. When present, the provider derives the
    /// current 6-digit code via `totp_helper::generate_totp_code` and forwards
    /// it as `twoFactorCode` to Filen, replicating what an authenticator app
    /// would do. Lets us drop the manual TOTP prompt on every reconnect.
    pub totp_secret: Option<secrecy::SecretString>,
    /// Optional Filen CLI API key (the `api_key` field of a Filen rclone
    /// profile). When present, `connect()` authenticates with it and skips the
    /// `/v3/login` call, which is what triggers the 2FA TOTP window. The
    /// password stays required: it derives the E2E master key.
    pub api_key: Option<secrecy::SecretString>,
}

impl FilenConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let email = config
            .username
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("Email required for Filen".to_string()))?;
        let password = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("Password required for Filen".to_string())
        })?;
        let two_factor_code = config
            .extra
            .get("two_factor_code")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let totp_secret = config
            .extra
            .get("totp_secret")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(secrecy::SecretString::from);
        let api_key = config
            .extra
            .get("filen_api_key")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(secrecy::SecretString::from);
        Ok(Self {
            email,
            password: password.into(),
            two_factor_code,
            totp_secret,
            api_key,
        })
    }
}

/// Internxt Drive configuration
#[derive(Debug, Clone)]
pub struct InternxtConfig {
    pub email: String,
    pub password: secrecy::SecretString,
    /// Optional TOTP code for accounts with 2FA enabled
    pub two_factor_code: Option<String>,
    /// Optional initial remote path
    pub initial_path: Option<String>,
}

impl InternxtConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let email = config.username.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("Email required for Internxt".to_string())
        })?;
        let password = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("Password required for Internxt".to_string())
        })?;
        let two_factor_code = config
            .extra
            .get("two_factor_code")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Ok(Self {
            email,
            password: password.into(),
            two_factor_code,
            initial_path: config.initial_path.clone(),
        })
    }
}

/// Infomaniak kDrive configuration (API Token)
#[derive(Debug, Clone)]
pub struct KDriveConfig {
    /// Bearer API token from Infomaniak dashboard
    pub api_token: secrecy::SecretString,
    /// kDrive ID (numeric)
    pub drive_id: String,
    /// Optional initial remote path
    pub initial_path: Option<String>,
}

impl KDriveConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let token = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("API token required for kDrive".to_string())
        })?;
        let drive_id = config.extra.get("drive_id").cloned().ok_or_else(|| {
            ProviderError::InvalidConfig("Drive ID required for kDrive".to_string())
        })?;
        // F6: Validate drive_id is numeric to prevent URL path traversal
        if !drive_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(ProviderError::InvalidConfig(
                "Drive ID must be numeric".to_string(),
            ));
        }
        Ok(Self {
            api_token: token.into(),
            drive_id,
            initial_path: config.initial_path.clone(),
        })
    }
}

/// Jottacloud configuration (Personal Login Token)
#[derive(Debug, Clone)]
pub struct JottacloudConfig {
    /// Base64-encoded Personal Login Token from Jottacloud settings
    pub login_token: secrecy::SecretString,
    /// Device name (default "Jotta")
    pub device: String,
    /// Mountpoint name (default "Archive")
    pub mountpoint: String,
    /// Optional initial remote path
    pub initial_path: Option<String>,
}

impl JottacloudConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let token = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("Login token required for Jottacloud".to_string())
        })?;
        let device = config
            .extra
            .get("device")
            .cloned()
            .unwrap_or_else(|| "Jotta".to_string());
        let mountpoint = config
            .extra
            .get("mountpoint")
            .cloned()
            .unwrap_or_else(|| "Archive".to_string());
        // Validate device/mountpoint don't contain path traversal
        if device.contains("..") || device.contains('/') {
            return Err(ProviderError::InvalidConfig(
                "Invalid device name".to_string(),
            ));
        }
        if mountpoint.contains("..") || mountpoint.contains('/') {
            return Err(ProviderError::InvalidConfig(
                "Invalid mountpoint name".to_string(),
            ));
        }
        Ok(Self {
            login_token: token.into(),
            device,
            mountpoint,
            initial_path: config.initial_path.clone(),
        })
    }
}

/// Drime Cloud configuration (API Token)
#[derive(Debug, Clone)]
pub struct DrimeCloudConfig {
    /// Bearer API token from Drime Cloud dashboard
    pub api_token: secrecy::SecretString,
    /// Optional initial remote path
    pub initial_path: Option<String>,
}

impl DrimeCloudConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let token = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("API token required for Drime".to_string())
        })?;
        Ok(Self {
            api_token: token.into(),
            initial_path: config.initial_path.clone(),
        })
    }
}

/// FileLu configuration (API Key)
#[derive(Debug, Clone)]
pub struct FileLuConfig {
    /// API key from FileLu account settings
    pub api_key: secrecy::SecretString,
    /// Optional initial remote path
    pub initial_path: Option<String>,
}

impl FileLuConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let api_key = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("API key required for FileLu".to_string())
        })?;
        Ok(Self {
            api_key: api_key.into(),
            initial_path: config.initial_path.clone(),
        })
    }
}

/// 4shared configuration (OAuth 1.0)
#[derive(Debug, Clone)]
pub struct FourSharedConfig {
    pub consumer_key: String,
    pub consumer_secret: secrecy::SecretString,
    pub access_token: secrecy::SecretString,
    pub access_token_secret: secrecy::SecretString,
}

/// Remote file/directory entry
///
/// Unified representation of a file or directory across all providers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteEntry {
    /// File or directory name
    pub name: String,
    /// Full path from root
    pub path: String,
    /// Whether this is a directory
    pub is_dir: bool,
    /// File size in bytes (0 for directories)
    pub size: u64,
    /// Last modification time (ISO 8601 string)
    pub modified: Option<String>,
    /// Permission string (Unix-style, e.g., "rwxr-xr-x")
    pub permissions: Option<String>,
    /// Owner name
    pub owner: Option<String>,
    /// Group name
    pub group: Option<String>,
    /// Whether this is a symbolic link
    pub is_symlink: bool,
    /// Link target (if symlink)
    pub link_target: Option<String>,
    /// MIME type (if known)
    pub mime_type: Option<String>,
    /// Provider-specific metadata
    #[serde(default)]
    pub metadata: std::collections::HashMap<String, String>,
}

impl RemoteEntry {
    /// Create a new directory entry
    pub fn directory(name: String, path: String) -> Self {
        Self {
            name,
            path,
            is_dir: true,
            size: 0,
            modified: None,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: Default::default(),
        }
    }

    /// Create a new file entry (used in tests and future provider implementations)
    #[allow(dead_code)]
    pub fn file(name: String, path: String, size: u64) -> Self {
        Self {
            name,
            path,
            is_dir: false,
            size,
            modified: None,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: Default::default(),
        }
    }

    /// Whether a recursive walk may descend into this entry.
    ///
    /// A symlink is unlinked, never followed (`sftp.rs` GAP-A02). `list`
    /// resolves a symlink-to-directory and reports `is_dir = true`, which is
    /// what callers need to render it, but descending into one opens a
    /// cur/parent cycle: a link to `..` makes the walk revisit its own parent
    /// under an ever longer path, so a `visited` set keyed on the path never
    /// catches it.
    ///
    /// Every recursive walk over `StorageProvider::list` must gate its descent
    /// on this, never on `is_dir` alone.
    pub fn is_walkable_dir(&self) -> bool {
        self.is_dir && !self.is_symlink
    }

    /// Get file extension (used in tests and MIME type detection)
    #[allow(dead_code)]
    pub fn extension(&self) -> Option<&str> {
        if self.is_dir {
            return None;
        }
        self.name
            .rsplit('.')
            .next()
            .filter(|ext| ext.len() < self.name.len())
    }
}

/// Does this message say the path is not there?
///
/// Two readers of this question existed with different vocabularies: the FTP
/// provider recognised "no such directory" and "cannot find", the CLI's
/// exit-code mapping recognised "does not exist", "file not exists" and "404",
/// and neither was a superset of the other. In a codebase where the same
/// question answered in two places is the defect being removed, a second
/// vocabulary is the same defect in miniature, so there is one list and both
/// ask it.
///
/// THAT SENTENCE WAS TRUE OF TWO READERS AND THERE WERE FIVE. Three more asked
/// the same question with three more lists: the CLI's `--force` delete path,
/// the AI remote tools' stat probe, and the library's existence probe. None was
/// a superset of another, and the divergences were not academic. `cannot find`
/// lived only here, and it is the wording Windows itself uses ("The system
/// cannot find the file specified"), so on Windows three of the five did not
/// recognise the operating system's own message. `doesn't exist` lived only in
/// the other two. And the library's list carried a bare `550`, which is the
/// same defect this function's own comment below describes for `404`, one
/// protocol over: FTP spends 550 on "file unavailable", which covers a missing
/// file AND a refused one, so a permission denial was read as an absence.
///
/// The repair recorded below never travelled to the list it came FROM. The
/// comment says the `404` needle came from the CLI; the CLI kept the untightened
/// version. A fix that stays where it was made is how one vocabulary becomes
/// five, so the three lists are gone and their callers ask this.
///
/// THE CONTRACT ONE OF THE ABSORBED LISTS CARRIED, kept because it belongs to
/// whichever function answers this question. This says "the path is not there",
/// NOT "the lookup did not complete": auth, connection, a provider 5xx and an
/// unsupported operation are all failures to find out, and none of them is an
/// absence. Callers that treat a failed lookup as permission to WRITE must go
/// through here, because reading every error as "absent" is fail-open, and on a
/// transient error it hands out a write on a path that may hold user data.
/// The same question, asked after removing the caller's own path from the text.
///
/// EVERY needle in the list below is a legal path component, and a server reply
/// carries the reason and the path in one string, so matching over the whole of
/// it cannot tell which half spoke. `404.html` is the case already recorded
/// below; `/no such/keep.txt` and `/not found/report.pdf` are the same defect
/// with a different needle, and a directory called `not found` is not exotic on
/// a machine where somebody was looking for something.
///
/// Callers that know which path they asked about should use this rather than
/// the bare function. The FTP provider has stripped the path since the needle
/// was tightened for `404`; the others did not, and the tightening did not
/// reach them, which is the same failure to travel that this whole function
/// exists to record.
pub fn message_names_a_missing_path_for(message: &str, echoed_path: &str) -> bool {
    message_names_a_missing_path(&reason_without_the_echoed_path(message, echoed_path))
}

/// Remove the caller's path from a server reply so only the reason is matched.
///
/// A one-character path carries no information and removing it damages the text
/// instead: stripping "/" from a reply would take every separator out of it.
///
/// No test covers that guard and the omission is deliberate rather than an
/// oversight. None of the current needles contains a separator, so today the
/// mangling changes no verdict and a test would pass with the guard deleted. It
/// is here against the needle somebody adds later, and it is said out loud so
/// nobody reads it as a checked rule.
pub fn reason_without_the_echoed_path(reply: &str, path: &str) -> String {
    if path.len() < 2 {
        return reply.to_string();
    }
    reply.replace(path, " ")
}

/// The kind of the OS error a message carries, read from its code.
///
/// `std::io::Error` prints an OS error as "{text} (os error {code})". The text
/// is the operating system's own and follows the user's language (Windows
/// "Spazio su disco insufficiente. (os error 112)", glibc in a GTK process
/// "Permesso negato (os error 13)"), so no English needle sees it; the code
/// is the same in every language. It is mapped by `std` for the platform this
/// build runs on, which is where the error was made. #1506 row 164.
///
/// Only the suffix as std prints it counts: a space before it, and after it
/// the end, a space or punctuation, so a file named `(os error 28).txt` or
/// `/x/(os error 28)` is not a code. When the message holds two different
/// codes, neither is trusted: a file name can carry one before or after the
/// real cause (Greptile and CodeRabbit, #1517/#1520), and the text then
/// decides as before. Callers that know the path should remove it first, as
/// `classify_sync_error` does.
pub fn os_error_kind(message: &str) -> Option<std::io::ErrorKind> {
    os_error_code(message).map(|code| std::io::Error::from_raw_os_error(code).kind())
}

/// The OS error code a message carries, by the rules of [`os_error_kind`].
fn os_error_code(message: &str) -> Option<i32> {
    const MARK: &str = "(os error ";
    let mut from = 0;
    let mut found_code: Option<i32> = None;
    while let Some(found) = message[from..].find(MARK) {
        let start = from + found;
        from = start + MARK.len();
        let spaced = start == 0 || message[..start].ends_with(' ');
        let rest = &message[from..];
        let Some(close) = rest.find(')') else {
            continue;
        };
        let after = rest[close + 1..].chars().next();
        let ends =
            after.is_none_or(|c| c.is_whitespace() || matches!(c, ',' | ';' | ':' | ')' | ']'));
        if !spaced || !ends {
            continue;
        }
        if let Ok(code) = rest[..close].trim().parse::<i32>() {
            match found_code {
                None => found_code = Some(code),
                Some(earlier) if earlier == code => {}
                Some(_) => return None,
            }
        }
    }
    found_code
}

/// The codes with which Windows says that a server's certificate does not
/// cover the host name: CERT_E_CN_NO_MATCH and SEC_E_WRONG_PRINCIPAL.
const WINDOWS_CERTIFICATE_NAME_CODES: [u32; 2] = [0x800B_010F, 0x8009_0322];

/// The other codes with which Windows refuses a server's certificate.
const WINDOWS_CERTIFICATE_CODES: [u32; 22] = [
    0x800B_0101, // CERT_E_EXPIRED
    0x800B_0102, // CERT_E_VALIDITYPERIODNESTING
    0x800B_0103, // CERT_E_ROLE
    0x800B_0104, // CERT_E_PATHLENCONST
    0x800B_0105, // CERT_E_CRITICAL
    0x800B_0106, // CERT_E_PURPOSE
    0x800B_0107, // CERT_E_ISSUERCHAINING
    0x800B_0108, // CERT_E_MALFORMED
    0x800B_0109, // CERT_E_UNTRUSTEDROOT
    0x800B_010A, // CERT_E_CHAINING
    0x800B_010C, // CERT_E_REVOKED
    0x800B_010D, // CERT_E_UNTRUSTEDTESTROOT
    0x800B_010E, // CERT_E_REVOCATION_FAILURE
    0x800B_0110, // CERT_E_WRONG_USAGE
    0x800B_0111, // TRUST_E_EXPLICIT_DISTRUST
    0x800B_0112, // CERT_E_UNTRUSTEDCA
    0x800B_0114, // CERT_E_INVALID_NAME: outside the issuer's name constraints
    0x8009_2010, // CRYPT_E_REVOKED
    0x8009_2012, // CRYPT_E_NO_REVOCATION_CHECK
    0x8009_2013, // CRYPT_E_REVOCATION_OFFLINE
    0x8009_0325, // SEC_E_UNTRUSTED_ROOT
    0x8009_0328, // SEC_E_CERT_EXPIRED
];

/// Whether a message carries the code of a certificate that does not cover
/// the host name ([`WINDOWS_CERTIFICATE_NAME_CODES`]).
///
/// SChannel's errors reach a message as text only, and the text is in the
/// language of Windows ("Il nome CN del certificato non corrisponde al valore
/// passato. (os error -2146762481)"): the code is what every language shares.
/// These values are not error numbers on Linux or macOS.
pub fn os_error_names_another_host(message: &str) -> bool {
    os_error_code(message)
        .is_some_and(|code| WINDOWS_CERTIFICATE_NAME_CODES.contains(&code.cast_unsigned()))
}

/// Whether a message carries the code of a server certificate that Windows
/// refused, for its name or for any other reason.
pub fn os_error_refuses_a_certificate(message: &str) -> bool {
    os_error_names_another_host(message)
        || os_error_code(message)
            .is_some_and(|code| WINDOWS_CERTIFICATE_CODES.contains(&code.cast_unsigned()))
}

/// An OS error kind that means the connection is gone.
pub fn os_error_kind_closes_the_session(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        kind,
        K::ConnectionReset
            | K::ConnectionAborted
            | K::BrokenPipe
            | K::NotConnected
            | K::UnexpectedEof
    )
}

pub fn message_names_a_missing_path(message: &str) -> bool {
    // An OS code decides on its own: it names the cause in every language,
    // and a translated text is invisible to the needles below.
    if let Some(kind) = os_error_kind(message) {
        return kind == std::io::ErrorKind::NotFound;
    }
    let lowered = message.to_ascii_lowercase();
    if [
        // The specific forms rather than a bare "no such". The bare version was
        // wider by one word and that word was the whole safety margin: a server
        // reply quotes the user's path back, so "550 /no such/keep.txt:
        // Permission denied" matched on the PATH and a refusal was read as an
        // absence. The object-store phrasings are named individually instead,
        // which is what the bare form was reaching for.
        "no such file",
        "no such directory",
        "no such object",
        "no such bucket",
        "no such key",
        "not found",
        "does not exist",
        // The contracted form, which two of the absorbed lists had and this
        // one did not. A vocabulary that knows one spelling of a phrase and
        // not the other is the divergence in miniature.
        "doesn't exist",
        "file not exists",
        // Windows' own wording, and the reason this list has to be the only
        // one: it lived here alone while three other readers answered the same
        // question, so a missing file on Windows was invisible to them.
        "cannot find",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
    {
        return true;
    }
    // `404` has to be a word of its own, not three digits anywhere in the text.
    //
    // The needle came from the CLI, where it read messages we had composed. It
    // now also reads raw server replies, and FTP servers quote the path inside
    // the reply: "550 /public_html/404.html: Permission denied" contains those
    // digits, so a refusal for permission came back as a file that is not
    // there. That is the mistake the caller three lines up warns against, made
    // by the vocabulary it calls, and `404.html` is a canonical file on exactly
    // the web hosting that FTP serves.
    //
    // Nothing real is lost by tightening it. Both CLI call sites list "not
    // found" alongside it, so the ordinary HTTP body is already matched by the
    // words; what only the digits can catch is "http 404" or "status: 404",
    // and those are a word of their own. The path-embedded form is the only
    // case dropped, and dropping it is the fix.
    //
    // The general shape is the one running through this branch: a message
    // carries the server's reason and the user's path, every keyword is a legal
    // path component, and matching over the whole string cannot tell which half
    // spoke. Here the boundary is enough because the needle is a single token.
    lowered
        .split_whitespace()
        .any(|token| token.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "404")
}

#[cfg(test)]
mod missing_path_vocabulary_tests {
    use super::{
        message_names_a_missing_path, message_names_a_missing_path_for,
        reason_without_the_echoed_path,
    };

    /// A path that merely contains "404" is not a missing path.
    ///
    /// The needle was written for messages we composed ourselves and is now
    /// also applied to raw FTP replies, which quote the path back: FTP servers
    /// answer "550 /public_html/404.html: Permission denied", and reading those
    /// digits as a verdict turns a refusal for permission into a file that is
    /// not there. `404.html` is a standard file on the web hosting FTP exists
    /// to serve, so this is the ordinary case and not a contrived one.
    ///
    /// The rows below the divider are what the needle is FOR, and they are here
    /// because tightening a match is how a rule gets silently switched off. The
    /// same care was owed to the 553 anchor and to the slash in `i/o error`.
    #[test]
    fn digits_inside_a_path_are_not_a_missing_path() {
        for message in [
            "550 /public_html/404.html: Permission denied",
            "550 /var/www/404/index.html: Permission denied",
            "553 Can't open /srv/404.html: Permission denied",
        ] {
            assert!(
                !message_names_a_missing_path(message),
                "{message:?} was read as a missing path because of the digits in the path"
            );
        }

        // ---- and the cases the needle exists to catch still match ----
        for message in [
            "HTTP 404",
            "404 Not Found",
            "status: 404",
            "server returned (404)",
            "error 404.",
        ] {
            assert!(
                message_names_a_missing_path(message),
                "{message:?} stopped being recognised: the tightening went too far"
            );
        }

        // The word-based needles are untouched and still carry the common case.
        for message in [
            "550 No such file or directory",
            "404 Not Found",
            "The specified key does not exist",
        ] {
            assert!(message_names_a_missing_path(message), "{message:?}");
        }
    }

    /// The wordings the four absorbed lists disagreed about.
    ///
    /// Each row was recognised by SOME reader of this question and not by
    /// others, which is what made the answer depend on which caller asked. The
    /// Windows row is the one that mattered in practice: `cannot find` lived in
    /// this list alone while three other readers answered the same question, so
    /// the operating system's own phrase for a missing file was invisible to
    /// them.
    #[test]
    fn every_wording_the_separate_lists_disagreed_about() {
        for message in [
            // Windows, verbatim. Known only here before the merge.
            "The system cannot find the file specified. (os error 2)",
            "The system cannot find the path specified.",
            // The contracted spelling. Known to the CLI delete path and the
            // stat probe, not to this list nor to the existence probe.
            "The remote object doesn't exist",
            // Object stores, which say "no such X" for three different X.
            "NoSuchKey: The specified key does not exist",
            "no such bucket",
            "no such object",
        ] {
            assert!(
                message_names_a_missing_path(message),
                "{message:?} is a missing path to at least one of the lists this replaced"
            );
        }
    }

    /// The needle matched on the PATH, not on the reason.
    ///
    /// Every needle in this vocabulary is a legal path component, and a server
    /// reply carries the reason and the path in one string. `404.html` was the
    /// case that tightened the digits; these are the same defect with the word
    /// needles, and the one that matters is the `speed` tool's overwrite guard:
    /// it treats "the path is not there" as permission to write and then
    /// delete, so a refusal read as an absence destroys a real file.
    #[test]
    fn a_needle_inside_the_users_own_path_is_not_a_reason() {
        // Bare matching cannot tell which half of the reply spoke, so this is
        // recorded as the limit of the unscoped function rather than as a pass.
        assert!(message_names_a_missing_path(
            "550 /no such file/keep.txt: Permission denied"
        ));

        // But the needles stay as narrow as the vocabulary allows, because the
        // callers that cannot pass a path depend on that margin. A bare "no
        // such" would match every one of these, and each is a plausible
        // directory on a machine where somebody was looking for something.
        for message in [
            "550 /no such/keep.txt: Permission denied",
            "550 /no such thing/report.pdf: Permission denied",
            "550 /archive/no such/a.bin: Permission denied",
        ] {
            assert!(
                !message_names_a_missing_path(message),
                "{message:?} matched on a path fragment: the needle is wider than the vocabulary"
            );
        }

        // Given the path the caller asked about, the reason is read alone.
        for (reply, path) in [
            (
                "550 /no such file/keep.txt: Permission denied",
                "/no such file/keep.txt",
            ),
            (
                "550 /not found/report.pdf: Permission denied",
                "/not found/report.pdf",
            ),
            (
                "550 /does not exist/a.bin: Permission denied",
                "/does not exist/a.bin",
            ),
        ] {
            assert!(
                !message_names_a_missing_path_for(reply, path),
                "{reply:?} was read as an absence because the PATH carried the needle"
            );
        }

        // And a genuine absence still reads as one once the path is removed.
        assert!(message_names_a_missing_path_for(
            "550 /srv/data/keep.txt: No such file or directory",
            "/srv/data/keep.txt"
        ));
    }

    /// A one-character path is left alone, or stripping it would gut the reply.
    #[test]
    fn a_single_character_path_is_not_stripped() {
        assert_eq!(
            reason_without_the_echoed_path("550 /: Permission denied", "/"),
            "550 /: Permission denied"
        );
    }

    /// A bare `550` is not an absence, and one of the absorbed lists said it was.
    ///
    /// FTP spends 550 on "requested action not taken: file unavailable", which
    /// covers a file that is not there AND a file the server refuses to give,
    /// so the code alone cannot tell absence from refusal. The library's
    /// existence probe matched it and turned a permission denial into "the file
    /// is not there", which is the same defect as the digits-in-a-path case
    /// above, one protocol over.
    ///
    /// Nothing is lost by dropping it. `sync.rs` pins that on FTP every 550
    /// reaching classification is permission denied whatever the text says, and
    /// a genuinely missing path arrives here as `ProviderError::NotFound`,
    /// whose Display is "Path not found", matched by the words.
    #[test]
    fn a_bare_550_is_not_an_absence() {
        for message in [
            "550 Permission denied",
            "550 Failed to change directory.",
            "Server error: 550",
        ] {
            assert!(
                !message_names_a_missing_path(message),
                "{message:?} was read as a missing path from the status code alone"
            );
        }

        // The refusal that also SAYS it is missing still matches, on the words.
        assert!(message_names_a_missing_path(
            "550 No such file or directory"
        ));
        assert!(message_names_a_missing_path("Path not found: /nope"));
    }
}

/// Item names a transfer lists beside its reason.
///
/// The names are chosen by the user and can contain any word a classifier
/// keys on (`quota`, `timeout`, `404`). They stay in the message the user
/// reads. Classification stops before this marker, so the name is not a
/// reason. See `without_unclassified_items`.
pub(crate) const UNCLASSIFIED_ITEM_LIST: &str = "\nFailed items: ";

/// The part of `raw` that may be classified: everything before
/// [`UNCLASSIFIED_ITEM_LIST`]. A message without the marker is unchanged.
pub(crate) fn without_unclassified_items(raw: &str) -> &str {
    match raw.split_once(UNCLASSIFIED_ITEM_LIST) {
        Some((head, _)) => head,
        None => raw,
    }
}

/// How the display text of [`ProviderError::TargetChanged`] starts, and of
/// every refusal of its family (the `CONNECTION_CHANGED: ...` errors of the
/// window's commands): what the session acts on is no longer what the caller
/// asked for.
pub const TARGET_CHANGED_MARKER: &str = "CONNECTION_CHANGED:";

/// Whether a rendered error is a refusal of that family.
///
/// The position of the marker decides, and nothing else: it counts where the
/// message starts, or behind wrappers only. An operation that reports a
/// failure puts its own words in front (`upload failed: CONNECTION_CHANGED:
/// ...`), and so can the window (`Error: ...`); a wrapper is letters, digits
/// and spaces closed by `: `. A marker later in the text is part of something
/// the error names, such as a remote path (`Connection reset while uploading
/// /CONNECTION_CHANGED: archive/a.txt`), and is not the refusal: that error is
/// classified as what it is.
///
/// No path is taken out of the text first. A file can be named after the
/// marker, or after the first words of the refusal itself (`CONNECTION_CHANGED:
/// the account`), and removing the caller's path then removed the refusal's
/// own start and the refused write was retried. A marker that stands where a
/// refusal starts is therefore read as the refusal whatever the file is
/// called: for a file whose relative path opens an error text with the marker
/// the answer is "not retried", which is the safe one of the two.
/// Twin: `isTargetChangedRefusal` in `src/utils/targetChanged.ts`; both run
/// `src/shared/target-changed-cases.json`.
pub fn is_target_changed_text(raw: &str) -> bool {
    raw.find(TARGET_CHANGED_MARKER)
        .is_some_and(|at| is_wrappers_only(&raw[..at]))
}

/// Whether what stands in front of the marker is nothing, or wrappers only.
/// Also used by `sync::typed_limit_kind`.
pub(crate) fn is_wrappers_only(prefix: &str) -> bool {
    let prefix = prefix.trim_start();
    if prefix.is_empty() {
        return true;
    }
    prefix.strip_suffix(": ").is_some_and(|wrappers| {
        wrappers.split(": ").all(|wrapper| {
            !wrapper.is_empty()
                && wrapper
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == ' ')
        })
    })
}

/// Provider error type
#[derive(Error, Debug)]
#[allow(dead_code)]
pub enum ProviderError {
    /// What the session acts on is no longer what the caller's plan was made
    /// for: another account's authorization, or a write target that moved
    /// (a GitHub session that left its protected branch). The text starts
    /// with [`TARGET_CHANGED_MARKER`] and claims no more than that.
    #[error(
        "CONNECTION_CHANGED: the account or the write target changed; reconnect and compare again"
    )]
    TargetChanged,

    /// An FTP reply that refused the command, by the status the reply parser
    /// read, and what we were doing (`during`: our own words, ` (while
    /// uploading /x)`). Never the server's text: the status alone is
    /// classified, so a reply whose text holds `HTTP 403` stays a 425 (T8).
    #[error("FTP status {code}: command rejected{during}")]
    FtpRefused { code: u16, during: String },

    #[error("Not connected to server")]
    NotConnected,

    #[error("Connection failed: {0}")]
    ConnectionFailed(String),

    #[error("Authentication failed: {0}")]
    AuthenticationFailed(String),

    /// The server's host key was refused: it differs from the one saved for
    /// the host, or the host has none saved and it was not accepted. A
    /// decision about who the server is, not a server that is down: the
    /// message says what to check, and a retry meets the same key.
    #[error("Host key rejected: {0}")]
    HostKeyRejected(String),

    #[error("Path not found: {0}")]
    NotFound(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// The provider rejected the upload because the file exceeds a hard per-file
    /// size limit (e.g. OpenDrive free/Basic plan = 100 MB). Distinct from
    /// PermissionDenied (not an authorization problem) and from QuotaExceeded
    /// (the account has room; this single file is just too big). Deterministic
    /// and non-retryable: the same oversized file always fails.
    #[error("File too large: {0}")]
    FileTooLarge(String),

    /// The provider refused the write because the account is full or has
    /// reached a plan limit (storage quota, maximum number of files), as a
    /// WebDAV 507 Insufficient Storage says. Distinct from FileTooLarge (this
    /// file alone is not the problem). Deterministic until the user frees
    /// space or upgrades: never retried.
    #[error("Storage quota exceeded: {0}")]
    QuotaExceeded(String),

    #[error("Path already exists: {0}")]
    AlreadyExists(String),

    #[error("Directory not empty: {0}")]
    DirectoryNotEmpty(String),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("Operation not supported: {0}")]
    NotSupported(String),

    #[error("Transfer cancelled")]
    Cancelled,

    #[error("Transfer failed: {0}")]
    TransferFailed(String),

    /// A parallel read refused itself: a window was not answered for the
    /// range it asked, or the object moved under the windows. Not a failed
    /// download; the caller reads the object on one stream instead. A type
    /// of its own, so a server message that happens to contain the same
    /// words is never taken for a refusal.
    #[error("{0}")]
    ParallelRefused(String),

    /// A window pinned with `If-Match` was answered `412`. It says what the
    /// server did, not why: the object was replaced, or the server refuses
    /// `If-Match` on the version it still serves. A type of its own, so a
    /// file name in a message is never taken for one; the path that pinned
    /// the window reads the object once more to tell the two apart.
    #[error("{0}")]
    PinRefused(String),

    /// A copy that had already written to its destination, then failed.
    /// Never retried another way (download and upload, file by file): the
    /// destination is no longer what a fresh copy starts from. The text says
    /// what was written and what is left to do.
    #[error("{0}")]
    PartialCopy(String),

    /// A copy that stopped before it wrote anything, and that must not be
    /// tried another way: the other way could overwrite what this one was
    /// refused for protecting. A type of its own, because a server's text
    /// ("not supported") would otherwise pick that other way. Never retried:
    /// the same request meets the same refusal.
    #[error("{0}")]
    CopyRefused(String),

    #[error("Timeout")]
    Timeout,

    #[error("Network error: {0}")]
    NetworkError(String),

    #[error("Parse error: {0}")]
    ParseError(String),

    #[error("Server error: {0}")]
    ServerError(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// The transport (TCP/SSH/TLS/HTTP keep-alive) was torn down by the peer
    /// after a successful connect+auth. Distinct from `ConnectionFailed`
    /// (which is a connect-time failure) and `NotConnected` (which is the
    /// pre-connect state). Surfaced when the next user action hits a dead
    /// session, typically because the server's idle reaper closed it.
    /// Carries enough context for the UI to offer a silent reconnect.
    #[error("Connection lost: {0}")]
    ConnectionLost(String),

    /// The target file/folder name contains a character the provider's storage
    /// backend forbids (sourced from rclone's restricted-character tables, see
    /// `restricted_chars.rs`). Caught at the shared command/transfer chokepoints
    /// BEFORE the name reaches the provider API, turning a silent rename/upload
    /// failure (discussion #272) into a clear, actionable message. `ch_display`
    /// is pre-rendered for humans (printable char quoted, control char as
    /// `U+00NN`); `provider` is the human label keying the table. The wording is
    /// stable so the GUI can detect and localize it (`errors.restrictedChar`).
    #[error("Restricted character {ch_display} is not allowed by {provider}")]
    RestrictedChar {
        ch_display: String,
        provider: String,
    },

    /// The endpoint is structurally read-only for this session, by design and
    /// not by missing permissions: an AeroShare friend's drive in Phase 1 is a
    /// replica you browse/pull from; every mutation must happen on the
    /// publisher's side. Distinct from `PermissionDenied` (a server rejected
    /// the credentials/ACL) and `NotSupported` (the protocol lacks the verb).
    /// The wording is stable so the GUI can detect and localize it.
    #[error("Read-only endpoint: {0}")]
    ReadOnly(String),

    #[error("Unknown error: {0}")]
    Unknown(String),

    #[error("{0}")]
    Other(String),
}

impl ProviderError {
    /// Check if this error is recoverable (can retry)
    #[allow(dead_code)]
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self,
            ProviderError::Timeout
                | ProviderError::NetworkError(_)
                | ProviderError::NotConnected
                | ProviderError::ConnectionLost(_)
        )
    }

    /// True if this error indicates the live session was torn down by the
    /// peer mid-flight. Caller can attempt a silent reconnect + replay.
    #[allow(dead_code)]
    pub fn is_connection_lost(&self) -> bool {
        matches!(self, ProviderError::ConnectionLost(_))
    }
}

/// Message fragments that mean the peer tore the session down: a server idle
/// timeout, a NAT eviction, a network blip, as opposed to a logical "path not
/// found" or a permission error.
///
/// This is a `const` and not a literal inside the function below so that other
/// layers can be checked against the real list instead of against a copy. A
/// copy is how this tree came to hold four different opinions about what a dead
/// connection looks like, and the copies did not agree: the sync taxonomy filed
/// "broken pipe" as a disk error and refused to retry it.
pub const SESSION_CLOSED_NEEDLES: &[&str] = &[
    "session closed",
    "channel closed",
    "channel is closed",
    "stream closed",
    "broken pipe",
    "connection reset",
    "connection aborted",
    "connection closed",
    "unexpected eof",
    "early eof",
    // What `std` itself prints for these kinds, which is not what the OS
    // prints and not what anyone writing this list by hand guessed:
    // ErrorKind::UnexpectedEof renders "unexpected end of file", and
    // ErrorKind::NotConnected renders "not connected", which also subsumes the
    // OS wording "transport endpoint is not connected". Verified by printing
    // them, and pinned by a test that iterates the kinds rather than a copy of
    // these strings.
    "unexpected end of file",
    "not connected",
    "epipe",
    "econnreset",
    "econnaborted",
    "the remote host closed the connection",
    "operation timed out",
    "ssh disconnect",
    "remote disconnected",
];

/// True when the message says the session was closed by the peer.
///
/// Used to upgrade misclassified errors (e.g. russh returning a generic error
/// string when the SFTP channel is dead) into [`ProviderError::ConnectionLost`]
/// so the command layer can attempt a silent reconnect.
pub fn is_session_closed_error_message(msg: &str) -> bool {
    // The OS code first: Windows "(os error 10054)" or a translated glibc
    // "Connessione azzerata dal corrispondente" carries no English needle.
    if os_error_kind(msg).is_some_and(os_error_kind_closes_the_session) {
        return true;
    }
    let m = msg.to_lowercase();
    SESSION_CLOSED_NEEDLES.iter().any(|p| m.contains(p))
}

/// Storage quota information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageInfo {
    /// Bytes used
    pub used: u64,
    /// Total bytes available
    pub total: u64,
    /// Bytes free
    pub free: u64,
    /// Bytes consumed by retained file versions, when the provider reports it
    /// (e.g. MEGAcmd `mega-df`). `None` when unknown/unsupported. Serialized as
    /// `versioningBytes` for the frontend quota bar.
    #[serde(
        default,
        rename = "versioningBytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub versioning_bytes: Option<u64>,
}

/// Which digests a backend can hand back for a file WITHOUT downloading it.
///
/// [`StorageProvider::supports_checksum`](crate::providers::StorageProvider::supports_checksum)
/// answers "is there one at all", which is all the sync engine needs. This
/// answers "which ones", which is what a user-facing surface needs in order to
/// say *before* the click that MD5 is not coming from a backend that only ever
/// returns SHA-1. Populated from
/// [`checksum_matrix`](crate::providers::checksum_matrix).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChecksumCapability {
    /// Canonical lowercase algorithm keys (`md5`, `sha256`, `quickxor`, ...),
    /// in the order a surface should offer them. Empty means this backend has
    /// no server-side digest at all.
    pub algorithms: Vec<String>,
    /// True when `algorithms` is what the backend *may* return but cannot be
    /// known until asked, because it depends on the server rather than on the
    /// protocol (FTP `FEAT`, WebDAV `oc:checksums`). A surface still offers
    /// them, and still reports honestly when one comes back absent.
    pub negotiated: bool,
    /// True when the digests describe the bytes AS STORED and those are not
    /// the plaintext the user sees: inside a crypt overlay the value is real
    /// and useful for "did the stored object change", but comparing it to a
    /// local hash of the same file will always differ. A surface that sets
    /// this must say so where the value is shown.
    pub ciphertext: bool,
    /// Stable token naming why a digest may still be missing for a given
    /// object (`s3-etag`, `b2-unverified`, ...). Callers render their own
    /// translated wording for it; it is never displayed raw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

/// File version metadata (for versioned providers like Google Drive, Dropbox, OneDrive)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileVersion {
    /// Version identifier
    pub id: String,
    /// Modification timestamp
    pub modified: Option<String>,
    /// Size in bytes
    pub size: u64,
    /// User who modified (if available)
    pub modified_by: Option<String>,
    /// A delete or hide marker (S3, B2): the file was deleted at `modified`,
    /// and the marker has no contents to download or restore.
    #[serde(default)]
    pub deleted: bool,
}

/// One row in the S3-family trash / version view (from ListObjectVersions).
///
/// Unlike [`FileVersion`] (per-key history, drops delete markers), a
/// `TrashEntry` captures every version AND delete marker under a prefix, so the
/// trash browse can show soft-deleted objects and offer restore/purge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashEntry {
    /// Raw object key exactly as returned by the backend. Restore and purge
    /// round-trip this token verbatim, so it stays byte-for-byte raw (ciphertext
    /// under a crypt overlay); the UI shows [`display_key`](Self::display_key).
    pub key: String,
    /// Human-facing key: equal to [`key`](Self::key) normally, and the decrypted
    /// plaintext key when a crypt overlay is live. Display only, never sent back
    /// for restore/purge (that uses the raw `key`), mirroring the #399 contract.
    pub display_key: String,
    /// S3 version identifier of this version or delete marker
    pub version_id: String,
    /// True when this row is a delete marker, false for a recoverable version
    pub is_delete_marker: bool,
    /// True when this is the latest version/marker for its key
    pub is_latest: bool,
    /// Size in bytes (0 for a delete marker)
    pub size: u64,
    /// Last modified timestamp (ISO 8601)
    pub last_modified: Option<String>,
}

/// Lock information for WebDAV locking
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockInfo {
    /// Lock token
    pub token: String,
    /// Lock owner
    pub owner: Option<String>,
    /// Lock timeout in seconds (0 = infinite)
    pub timeout: u64,
    /// Whether this is an exclusive lock
    pub exclusive: bool,
}

/// Share permission for advanced sharing
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharePermission {
    /// Permission role: "reader", "writer", "commenter", "owner"
    pub role: String,
    /// Target type: "user", "group", "domain", "anyone"
    pub target_type: String,
    /// Target email or identifier (empty for "anyone")
    pub target: String,
}

/// Change tracking entry (for delta sync)
#[derive(Debug, Clone, Serialize)]
pub struct ChangeEntry {
    /// File/folder path or ID
    pub file_id: String,
    /// File name
    pub name: String,
    /// Change type: "created", "modified", "deleted", "renamed"
    pub change_type: String,
    /// MIME type of the changed file
    pub mime_type: Option<String>,
    /// Timestamp of the change
    pub timestamp: Option<String>,
    /// Whether the file was trashed/deleted
    pub removed: bool,
}

/// Transfer progress information (for future progress events)
#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)]
pub struct TransferProgressInfo {
    /// Bytes transferred so far
    pub bytes_transferred: u64,
    /// Total bytes to transfer
    pub total_bytes: u64,
    /// Progress percentage (0-100)
    pub percentage: f64,
    /// Current transfer speed in bytes/second
    pub speed_bps: u64,
    /// Estimated time remaining in seconds
    pub eta_seconds: Option<u64>,
}

#[allow(dead_code)]
impl TransferProgressInfo {
    pub fn new(bytes_transferred: u64, total_bytes: u64) -> Self {
        let percentage = if total_bytes > 0 {
            (bytes_transferred as f64 / total_bytes as f64) * 100.0
        } else {
            0.0
        };

        Self {
            bytes_transferred,
            total_bytes,
            percentage,
            speed_bps: 0,
            eta_seconds: None,
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn destination_options_leave_out_transport_policy() {
        let mut flagged = std::collections::HashMap::new();
        flagged.insert("preset".to_string(), "x".to_string());
        let plain = super::non_secret_destination_options(&flagged);
        for (key, value) in [
            ("trust_unknown_hosts", "true"),
            ("allow_scp_fallback", "false"),
            ("verify_cert", "false"),
            ("trust_pasv_address", "true"),
            ("private_key_path", "/home/u/.ssh/id_ed25519"),
        ] {
            flagged.insert(key.to_string(), value.to_string());
        }
        assert_eq!(super::non_secret_destination_options(&flagged), plain);
        flagged.insert("container".to_string(), "c".to_string());
        assert_ne!(super::non_secret_destination_options(&flagged), plain);
    }
    #[test]
    fn legacy_zero_ports_resolve_the_same_defaults_as_new_profiles() {
        fn config(kind: super::ProviderType, preset: Option<&str>) -> super::ProviderConfig {
            super::ProviderConfig {
                name: "synthetic legacy profile".into(),
                provider_type: kind,
                host: "example.invalid".into(),
                port: Some(0),
                username: None,
                password: None,
                initial_path: None,
                extra: preset
                    .map(|id| [("provider_id".into(), id.into())].into_iter().collect())
                    .unwrap_or_default(),
            }
        }
        for spec in &crate::connection_manifest::manifest().protocols {
            let kind = super::ProviderType::from_lowercase(&spec.token).unwrap();
            assert_eq!(
                config(kind, None).effective_port(),
                spec.default_port,
                "{}",
                spec.token
            );
        }
        for preset in &crate::connection_manifest::manifest().presets {
            let kind = super::ProviderType::from_lowercase(&preset.protocol).unwrap();
            let expected = preset
                .defaults
                .get("port")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(u64::from(kind.default_port()));
            assert_eq!(
                u64::from(config(kind, Some(&preset.id)).effective_port()),
                expected,
                "{}",
                preset.id
            );
        }
    }

    #[test]
    fn saved_connection_aliases_reach_their_native_provider() {
        use super::ProviderType;
        for (alias, expected) in [
            ("blomp", ProviderType::Swift),
            ("tabdigital", ProviderType::WebDav),
            ("felicloud", ProviderType::WebDav),
            ("pixelunion", ProviderType::Immich),
            ("webdavs", ProviderType::WebDav),
        ] {
            assert_eq!(
                ProviderType::from_lowercase(alias),
                Some(expected),
                "{alias}"
            );
        }
    }

    /// The needles must match the strings `std` actually prints for a socket
    /// that has died, not the ones they sound like.
    ///
    /// The corpus is the `ErrorKind` set itself and the text comes from
    /// `Error::from(kind).to_string()`, so `std` is the authority on its own
    /// wording rather than a list someone typed. That mattered: the list held
    /// "unexpected eof" while `std` prints "unexpected end of file", and it
    /// held the OS wording "transport endpoint is not connected" while `std`
    /// prints "not connected". Both gaps were invisible to a reader and to
    /// every test written from the same guesses.
    #[test]
    fn the_needles_match_what_std_prints_for_a_dead_socket() {
        use std::io::{Error, ErrorKind};

        let kinds = [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::NotConnected,
            ErrorKind::UnexpectedEof,
        ];
        let mut missed = Vec::new();
        for kind in kinds {
            let text = Error::from(kind).to_string();
            if !is_session_closed_error_message(&text) {
                missed.push(format!("{kind:?} prints {text:?}"));
            }
        }
        assert!(
            missed.is_empty(),
            "{} of {} socket error kinds print something no needle matches, so \
             the layer above cannot tell the connection is gone: {missed:?}",
            missed.len(),
            kinds.len()
        );
    }

    use super::*;

    /// The two readers of a changed-target refusal, this one and
    /// `isTargetChangedRefusal` in the window, answer one table the same way.
    #[test]
    fn a_changed_target_refusal_is_read_as_the_shared_table_says() {
        #[derive(serde::Deserialize)]
        struct Case {
            text: String,
            refusal: bool,
        }
        #[derive(serde::Deserialize)]
        struct Table {
            cases: Vec<Case>,
        }
        let table: Table = serde_json::from_str(include_str!(
            "../../../src/shared/target-changed-cases.json"
        ))
        .expect("the shared table parses");
        assert!(table.cases.len() > 20);
        for case in &table.cases {
            assert_eq!(
                is_target_changed_text(&case.text),
                case.refusal,
                "{}",
                case.text
            );
        }
        assert!(is_target_changed_text(
            &ProviderError::TargetChanged.to_string()
        ));
    }

    /// The refusal's marker is never produced bare, in any native source
    /// outside its tests: the word with no colon is no refusal for either
    /// reader (the shared table's "CONNECTION_CHANGED" row), so a producer
    /// that wrote it would be retried as an ordinary failure. Every
    /// occurrence of the word is the colon form, `{CONNECTION_CHANGED_MARKER}:`
    /// in a format string, the constant's definition or its import, a reader
    /// (`starts_with`, `contains`, a match arm), or `IpcError::Marker`, which
    /// `sync::ipc_error_parts` renders with its colon (pinned by its test, the
    /// render a row of the shared table).
    #[test]
    fn no_native_producer_writes_the_changed_target_marker_without_its_colon() {
        assert!(TARGET_CHANGED_MARKER.ends_with(':'));
        let test_module = regex::Regex::new(
            r"(?ms)^#\[cfg\(test\)\]\n(?:#\[[^\n]*\]\n)*mod [A-Za-z0-9_]+ \{\n.*?^\}\n",
        )
        .unwrap();
        let reader =
            regex::Regex::new(r"(?:starts_with|contains)\((?:crate::)?(?:provider_commands::)?$")
                .unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let (mut files, mut bare) = (0, Vec::new());
        for entry in walkdir::WalkDir::new(&root) {
            let entry = entry.unwrap();
            if entry.path().extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            files += 1;
            let source = std::fs::read_to_string(entry.path()).unwrap();
            let production = test_module.replace_all(&source, "");
            for line in production.lines() {
                let code = line.trim_start();
                if code.starts_with("//")
                    || code.starts_with("use ")
                    || code.starts_with(
                        "pub const CONNECTION_CHANGED_MARKER: &str = \"CONNECTION_CHANGED\";",
                    )
                {
                    continue;
                }
                for (at, word) in line.match_indices("CONNECTION_CHANGED") {
                    let (before, rest) = (&line[..at], &line[at + word.len()..]);
                    let colon = rest.starts_with(':') || rest.starts_with("_MARKER}:");
                    let read = reader.is_match(before)
                        || (before.ends_with('"') && rest.starts_with("\" =>"));
                    let marker = before.ends_with("Marker(\"") && rest.starts_with("\")");
                    if !(colon || read || marker) {
                        bare.push(format!("{}: {}", entry.path().display(), line.trim()));
                    }
                }
            }
        }
        assert!(files > 100, "read {files} files");
        assert!(
            bare.is_empty(),
            "the marker written bare:\n{}",
            bare.join("\n")
        );
    }
    use std::collections::HashMap;

    #[test]
    fn test_provider_type_default_port() {
        assert_eq!(ProviderType::Ftp.default_port(), 21);
        assert_eq!(ProviderType::Ftps.default_port(), 990);
        assert_eq!(ProviderType::Sftp.default_port(), 22);
        assert_eq!(ProviderType::WebDav.default_port(), 443);
        assert_eq!(ProviderType::S3.default_port(), 443);
    }

    #[test]
    fn test_remote_entry_extension() {
        let file = RemoteEntry::file(
            "document.pdf".to_string(),
            "/path/document.pdf".to_string(),
            1000,
        );
        assert_eq!(file.extension(), Some("pdf"));

        let dir = RemoteEntry::directory("folder".to_string(), "/path/folder".to_string());
        assert_eq!(dir.extension(), None);

        let no_ext = RemoteEntry::file("Makefile".to_string(), "/path/Makefile".to_string(), 500);
        assert_eq!(no_ext.extension(), None);
    }

    #[test]
    fn test_s3_custom_http_endpoint_keeps_configured_port_and_path_style_default() {
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "garage-bucket".to_string());
        extra.insert("region".to_string(), "garage".to_string());

        let config = ProviderConfig {
            name: "Garage".to_string(),
            provider_type: ProviderType::S3,
            host: "http://localhost".to_string(),
            port: Some(3900),
            username: Some("access".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };

        let s3_config = S3Config::from_provider_config(&config).unwrap();
        assert_eq!(s3_config.endpoint.as_deref(), Some("http://localhost:3900"));
        assert!(s3_config.path_style);
    }

    #[test]
    fn test_s3_explicit_virtual_host_style_is_preserved() {
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "bucket".to_string());
        extra.insert("region".to_string(), "us-east-1".to_string());
        extra.insert("path_style".to_string(), "false".to_string());

        let config = ProviderConfig {
            name: "Virtual Hosted".to_string(),
            provider_type: ProviderType::S3,
            host: "s3.example.com".to_string(),
            port: Some(443),
            username: Some("access".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };

        let s3_config = S3Config::from_provider_config(&config).unwrap();
        assert_eq!(
            s3_config.endpoint.as_deref(),
            Some("https://s3.example.com")
        );
        assert!(!s3_config.path_style);
    }

    #[test]
    fn test_s3_explicit_endpoint_overrides_gui_host() {
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "test".to_string());
        extra.insert("region".to_string(), "garage".to_string());
        extra.insert("endpoint".to_string(), "s3.garage.localhost".to_string());
        extra.insert("path_style".to_string(), "false".to_string());

        let config = ProviderConfig {
            name: "Garage".to_string(),
            provider_type: ProviderType::S3,
            host: "http://localhost".to_string(),
            port: Some(3900),
            username: Some("access".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };

        let s3_config = S3Config::from_provider_config(&config).unwrap();
        assert_eq!(
            s3_config.endpoint.as_deref(),
            Some("http://s3.garage.localhost:3900")
        );
        assert!(!s3_config.path_style);
    }

    #[test]
    fn test_mega_s4_endpoint_rejects_unknown_region() {
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "bucket".to_string());
        extra.insert("region".to_string(), "us-east-1".to_string());
        extra.insert(
            "endpoint".to_string(),
            "s3.us-east-1.s4.mega.io".to_string(),
        );

        let config = ProviderConfig {
            name: "MEGA S4".to_string(),
            provider_type: ProviderType::S3,
            host: String::new(),
            port: Some(443),
            username: Some("access".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };

        let err = S3Config::from_provider_config(&config).unwrap_err();
        assert!(matches!(err, ProviderError::InvalidConfig(_)));
        assert!(err.to_string().contains("Invalid MEGA S4 region"));
    }

    #[test]
    fn test_mega_s4_endpoint_accepts_supported_region() {
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "bucket".to_string());
        extra.insert("region".to_string(), "eu-central-1".to_string());
        extra.insert(
            "endpoint".to_string(),
            "s3.eu-central-1.s4.mega.io".to_string(),
        );

        let config = ProviderConfig {
            name: "MEGA S4".to_string(),
            provider_type: ProviderType::S3,
            host: String::new(),
            port: Some(443),
            username: Some("access".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };

        let s3_config = S3Config::from_provider_config(&config).unwrap();
        assert_eq!(s3_config.region, "eu-central-1");
    }

    fn mega_s4_config(endpoint: &str, region: &str) -> ProviderConfig {
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "bucket".to_string());
        extra.insert("region".to_string(), region.to_string());
        extra.insert("endpoint".to_string(), endpoint.to_string());
        ProviderConfig {
            name: "MEGA S4".to_string(),
            provider_type: ProviderType::S3,
            host: String::new(),
            port: Some(443),
            username: Some("access".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        }
    }

    #[test]
    fn test_mega_s4_current_host_accepts_only_published_regions() {
        let ok = S3Config::from_provider_config(&mega_s4_config(
            "https://s3.eu-amsterdam-1.megas4.com",
            "eu-amsterdam-1",
        ))
        .unwrap();
        assert_eq!(ok.region, "eu-amsterdam-1");
        let virtual_ok = S3Config::from_provider_config(&mega_s4_config(
            "https://bucket.s3.ap-tokyo-2.megas4.com",
            "ap-tokyo-2",
        ))
        .unwrap();
        assert_eq!(virtual_ok.region, "ap-tokyo-2");

        // The four old ids stay valid only on the old domain.
        let err = S3Config::from_provider_config(&mega_s4_config(
            "https://s3.eu-amsterdam-1.megas4.com",
            "eu-central-1",
        ))
        .unwrap_err();
        assert!(err.to_string().contains("Invalid MEGA S4 region"));
        let err = S3Config::from_provider_config(&mega_s4_config(
            "s3.eu-central-1.s4.mega.io",
            "eu-amsterdam-1",
        ))
        .unwrap_err();
        assert!(err.to_string().contains("Invalid MEGA S4 region"));
    }

    #[test]
    fn test_mega_s4_lookalike_host_is_not_an_s4_endpoint() {
        // us-east-1 would be rejected on a real S4 host. A lookalike must
        // not take that path.
        let config = S3Config::from_provider_config(&mega_s4_config(
            "https://s4.mega.io.example",
            "us-east-1",
        ))
        .unwrap();
        assert_eq!(config.region, "us-east-1");
        let config =
            S3Config::from_provider_config(&mega_s4_config("https://notmegas4.com", "us-east-1"))
                .unwrap();
        assert_eq!(config.region, "us-east-1");
        let config =
            S3Config::from_provider_config(&mega_s4_config("https://nots4.mega.io", "us-east-1"))
                .unwrap();
        assert_eq!(config.region, "us-east-1");
    }

    #[test]
    fn test_mega_config_defaults_to_megacmd_for_legacy_profiles() {
        let config = ProviderConfig {
            name: "MEGA".to_string(),
            provider_type: ProviderType::Mega,
            host: "mega.nz".to_string(),
            port: None,
            username: Some("user@example.com".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra: HashMap::new(),
        };

        let mega_config = MegaConfig::from_provider_config(&config).unwrap();
        assert_eq!(mega_config.connection_mode, MegaConnectionMode::MegaCmd);
    }

    #[test]
    fn test_mega_config_parses_explicit_native_mode() {
        let mut extra = HashMap::new();
        extra.insert("mega_mode".to_string(), "native".to_string());

        let config = ProviderConfig {
            name: "MEGA".to_string(),
            provider_type: ProviderType::Mega,
            host: "mega.nz".to_string(),
            port: None,
            username: Some("user@example.com".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };

        let mega_config = MegaConfig::from_provider_config(&config).unwrap();
        assert_eq!(mega_config.connection_mode, MegaConnectionMode::Native);
    }
    /// No error payload repeats what its own variant already prints.
    ///
    /// `ProviderError` renders through `thiserror`, so `NotFound(String)` is
    /// shown as `Path not found: {0}`. A payload that says it again gives the
    /// user `Path not found: File not found: /x`. #791 fixed the sites that
    /// repeated the prefix verbatim and declared the rest as a follow-up: the
    /// rest were thirteen sites saying `File not found:` or `Directory not
    /// found:` inside `NotFound`, plus two saying `Connection failed:` inside
    /// `ConnectionFailed`.
    ///
    /// Two properties of this guard are deliberate, and both come from how
    /// that follow-up was missed for a month.
    ///
    /// The prefixes are read from the `#[error(...)]` attributes in this file
    /// instead of being typed here, for the reason the corpus above already
    /// gives: a hand-typed list goes stale the moment an error string is
    /// reworded, and then the guard passes while the defect returns.
    ///
    /// The match is on the last two words of each prefix rather than on the
    /// whole of it, because the thirteen did not repeat the prefix literally,
    /// they repeated its meaning with a different first word. A guard that
    /// looked for `Path not found:` alone would have found two sites out of
    /// fifteen and reported a clean tree.
    ///
    /// The walk recurses. A flat `read_dir` misses `filen/mod.rs`, `github/`,
    /// `gitlab/` and `mtp/`, and three of the fifteen lived in `filen/mod.rs`:
    /// the first sweep that looked for this class used `providers/*.rs` and
    /// undercounted for exactly that reason.
    #[test]
    fn no_error_payload_repeats_its_own_prefix() {
        // (variant, last two words of the text it prints before the payload)
        let mut prefixes: Vec<(String, String)> = Vec::new();
        let mut pending: Option<String> = None;
        for line in include_str!("types.rs").lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("#[error(\"") {
                pending = rest
                    .split_once('"')
                    .and_then(|(msg, _)| msg.split_once(": {"))
                    .map(|(prefix, _)| prefix.to_ascii_lowercase());
                continue;
            }
            if let Some(prefix) = pending.take() {
                let variant: String = trimmed
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                let words: Vec<&str> = prefix.split_whitespace().collect();
                if variant.starts_with(char::is_uppercase) && words.len() >= 2 {
                    prefixes.push((variant, words[words.len() - 2..].join(" ")));
                }
            }
        }
        assert!(
            prefixes.len() >= 10,
            "the prefix corpus came out with {} entries, so this guard would pass without looking",
            prefixes.len()
        );

        fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("providers directory must be readable") {
                let path = entry.expect("readable dir entry").path();
                if path.is_dir() {
                    rs_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        rs_files(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers"),
            &mut files,
        );
        assert!(
            files.len() > 50,
            "only {} provider sources were walked, the recursion or the root is wrong",
            files.len()
        );

        let mut found: Vec<String> = Vec::new();
        for path in &files {
            let src = std::fs::read_to_string(path).expect("readable source file");
            for (variant, tail) in &prefixes {
                // `format!(` and the literal are not always adjacent: provider
                // sources wrap long calls, so the string starts on the next line
                // after whitespace. Requiring `format!("` misses those, and four
                // repeated prefixes lived in exactly that shape.
                let opener = format!("{variant}(format!(");
                for (offset, _) in src.match_indices(&opener) {
                    let rest = src[offset + opener.len()..].trim_start();
                    let Some(payload) = rest.strip_prefix('"') else {
                        continue;
                    };
                    let literal: String = payload
                        .chars()
                        .take_while(|c| *c != '"')
                        .collect::<String>()
                        .to_lowercase();
                    // The phrase can sit at any word position, not only the first
                    // two. "ocs json parse error: {}" renders as "Parse error: ocs
                    // json parse error: ...", and a guard that only looked at the
                    // first two words passed it: three such payloads survived the
                    // sweep that was supposed to close this class.
                    //
                    // What separates a duplication from a sentence that happens to
                    // use the same words is the colon. A heading restates what the
                    // variant prints; "asset '{}' not found in release '{}'" names
                    // the missing object and is correct English. Matching on the
                    // colon alone leaves the twenty payloads of that second kind
                    // untouched and needs no list of exceptions, which matters
                    // because a guard that flags correct code gets deleted.
                    //
                    // Declared limit: a duplication written as a sentence with no
                    // colon is not caught, on purpose. The whole literal is read
                    // rather than a fixed window, because a long qualifier would
                    // otherwise push the phrase out of view.
                    if let Some(idx) = literal.find(&format!("{tail}:")) {
                        let line = src[..offset].lines().count();
                        let upto = (idx + tail.len() + 1).min(literal.len());
                        found.push(format!(
                            "{}:{line}: {variant} payload repeats \"{tail}\" in \"{}\"",
                            path.display(),
                            &literal[..upto]
                        ));
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "an error payload repeats what its variant already prints, so the user reads it twice:\n{}",
            found.join("\n")
        );
    }
}

#[cfg(test)]
mod s3_preset_without_endpoint_tests {
    use super::*;

    fn build(provider_id: &str, host: &str, extra: &[(&str, &str)]) -> Result<S3Config, String> {
        let mut map = std::collections::HashMap::from([
            ("provider_id".to_string(), provider_id.to_string()),
            ("bucket".to_string(), "b".to_string()),
            // A real AWS region: the guard on `auto` and empty regions in
            // `S3Provider` does not stop this one.
            ("region".to_string(), "eu-central-1".to_string()),
        ]);
        for (key, value) in extra {
            map.insert(key.to_string(), value.to_string());
        }
        S3Config::from_provider_config(&ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::S3,
            host: host.to_string(),
            port: None,
            username: Some("key".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra: map,
        })
        .map_err(|error| error.to_string())
    }

    /// Every S3 preset of the manifest, so a new one is covered on arrival.
    #[test]
    fn no_service_preset_falls_back_to_amazon() {
        let mut refused = Vec::new();
        for preset in &crate::connection_manifest::manifest().presets {
            if preset.protocol != "s3" || preset.generic || preset.id == "amazon-s3" {
                continue;
            }
            for (host, endpoint) in [("", ""), ("  ", "  "), ("s3.amazonaws.com", "")] {
                let error = build(&preset.id, host, &[("endpoint", endpoint)])
                    .err()
                    .unwrap_or_else(|| panic!("{} went on without an endpoint", preset.id));
                assert!(
                    error.contains("S3 endpoint required"),
                    "{}: {error}",
                    preset.id
                );
            }
            refused.push(preset.id.as_str());
        }
        for id in [
            "backblaze",
            "idrive-e2",
            "minio",
            "neon-s3",
            "oracle-cloud",
            "storj",
        ] {
            assert!(refused.contains(&id), "{id} left the manifest");
        }
    }

    #[test]
    fn the_refusal_names_the_field_to_fill_in() {
        assert!(build("neon-s3", "", &[])
            .unwrap_err()
            .contains("Endpoint field"));
        assert!(build("cloudflare-r2", "", &[])
            .unwrap_err()
            .contains("Account ID field"));
    }

    #[test]
    fn an_alias_of_a_preset_is_refused_too() {
        let (alias, _) = crate::connection_manifest::manifest()
            .preset_aliases
            .iter()
            .find(|(_, id)| crate::connection_manifest::s3_preset_needs_endpoint(id))
            .expect("an S3 preset with an alias");
        assert!(build(alias, "", &[]).is_err(), "{alias}");
    }

    /// Amazon S3 and the generic tile keep the endpoint built from the region,
    /// and a preset whose endpoint is typed or sits in the host is let through.
    #[test]
    fn amazon_generic_and_filled_in_presets_still_build() {
        for id in ["amazon-s3", "custom-s3"] {
            assert_eq!(build(id, "", &[]).expect(id).endpoint, None, "{id}");
        }
        let typed = build("neon-s3", "", &[("endpoint", "https://s3.example.test")]);
        assert_eq!(
            typed.unwrap().endpoint.as_deref(),
            Some("https://s3.example.test")
        );
        let in_host = build("minio", "minio.example.test", &[]);
        assert_eq!(
            in_host.unwrap().endpoint.as_deref(),
            Some("https://minio.example.test")
        );
    }
}

#[cfg(test)]
mod s3_config_assume_role_tests {
    use super::*;
    use secrecy::ExposeSecret;

    fn s3_cfg(mut extra: std::collections::HashMap<String, String>) -> S3Config {
        // Every surface stamps the Filen Desktop preset's own endpoint; without
        // one the config is refused.
        if extra.values().any(|value| value == "filen-desktop-s3") {
            extra
                .entry("endpoint".to_string())
                .or_insert_with(|| "https://local.s3.filen.io:1800".to_string());
        }
        let config = ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::S3,
            host: "s3.amazonaws.com".to_string(),
            port: None,
            username: Some("AKIA".to_string()),
            password: Some("secret".to_string()),
            initial_path: None,
            extra,
        };
        S3Config::from_provider_config(&config).unwrap()
    }

    /// A Telnyx profile signs with its account API key as the access key id.
    #[test]
    fn a_debug_print_of_the_config_never_shows_its_keys() {
        let config = ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::S3,
            host: String::new(),
            port: None,
            username: Some("telnyx-0123456789ab".to_string()),
            password: Some("KEY0199abcdef".to_string()),
            initial_path: None,
            extra: [
                ("bucket", "data"),
                ("endpoint", "https://us-central-1.telnyxcloudstorage.com"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        };
        let config = S3Config::from_provider_config(&config).unwrap();
        assert_eq!(config.access_key_id, "KEY0199abcdef");
        let shown = format!("{config:?}");
        assert!(!shown.contains("KEY0199abcdef"), "{shown}");
        assert!(shown.contains("data"), "{shown}");
    }

    #[test]
    fn assume_role_fields_absent_by_default() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        let cfg = s3_cfg(extra);
        assert!(cfg.role_arn.is_none());
        assert!(cfg.role_external_id.is_none());
        assert!(cfg.role_session_name.is_none());
        assert!(cfg.role_duration_seconds.is_none());
    }

    #[test]
    fn assume_role_fields_parsed_from_extra() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        extra.insert(
            "role_arn".to_string(),
            "arn:aws:iam::123456789012:role/Demo".to_string(),
        );
        extra.insert("role_external_id".to_string(), "ext-42".to_string());
        extra.insert("role_session_name".to_string(), "team-sync".to_string());
        extra.insert("role_duration_seconds".to_string(), "7200".to_string());
        let cfg = s3_cfg(extra);
        assert_eq!(
            cfg.role_arn.as_deref(),
            Some("arn:aws:iam::123456789012:role/Demo")
        );
        assert_eq!(cfg.role_external_id.as_deref(), Some("ext-42"));
        assert_eq!(cfg.role_session_name.as_deref(), Some("team-sync"));
        assert_eq!(cfg.role_duration_seconds, Some(7200));
        // Base credentials are preserved (the signer uses them until a role is
        // assumed at connect time).
        assert_eq!(cfg.access_key_id, "AKIA");
        assert_eq!(cfg.secret_access_key.expose_secret(), "secret");
    }

    #[test]
    fn out_of_range_duration_is_dropped() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        // Below the 900s STS floor and above the 43200s ceiling are rejected,
        // as is a non-numeric value; AWS then applies the role default.
        for bad in ["1", "60", "100000", "not-a-number"] {
            extra.insert("role_duration_seconds".to_string(), bad.to_string());
            let cfg = s3_cfg(extra.clone());
            assert!(
                cfg.role_duration_seconds.is_none(),
                "duration {bad} should be rejected"
            );
        }
        extra.insert("role_duration_seconds".to_string(), "900".to_string());
        assert_eq!(s3_cfg(extra.clone()).role_duration_seconds, Some(900));
        extra.insert("role_duration_seconds".to_string(), "43200".to_string());
        assert_eq!(s3_cfg(extra).role_duration_seconds, Some(43200));
    }

    #[test]
    fn blank_role_fields_are_treated_as_absent() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        extra.insert("role_arn".to_string(), "   ".to_string());
        extra.insert("role_external_id".to_string(), "".to_string());
        let cfg = s3_cfg(extra);
        assert!(cfg.role_arn.is_none());
        assert!(cfg.role_external_id.is_none());
    }

    #[test]
    fn mfa_fields_parsed_from_extra() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        extra.insert(
            "role_arn".to_string(),
            "arn:aws:iam::123456789012:role/Demo".to_string(),
        );
        extra.insert(
            "role_mfa_serial".to_string(),
            "arn:aws:iam::123456789012:mfa/user".to_string(),
        );
        extra.insert("role_mfa_token_code".to_string(), "654321".to_string());
        let cfg = s3_cfg(extra);
        assert_eq!(
            cfg.role_mfa_serial.as_deref(),
            Some("arn:aws:iam::123456789012:mfa/user")
        );
        // The one-time code is wrapped in SecretString (zeroized on drop).
        assert_eq!(
            cfg.role_mfa_token_code.as_ref().map(|s| s.expose_secret()),
            Some("654321")
        );
    }

    #[test]
    fn blank_mfa_fields_are_treated_as_absent() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        extra.insert("role_mfa_serial".to_string(), "   ".to_string());
        extra.insert("role_mfa_token_code".to_string(), "".to_string());
        let cfg = s3_cfg(extra);
        assert!(cfg.role_mfa_serial.is_none());
        assert!(cfg.role_mfa_token_code.is_none());
    }

    #[test]
    fn filen_desktop_s3_skips_directory_markers() {
        // Every spelling a surface actually writes: the GUI and
        // apply_profile_options use provider_id, the WebDAV reader also accepts
        // providerId and _aeroftp_provider_id, and S3 preset defaults stamp
        // _aeroftp_s3_provider_id.
        for key in [
            "provider_id",
            "providerId",
            "_aeroftp_provider_id",
            "_aeroftp_s3_provider_id",
        ] {
            let mut extra = std::collections::HashMap::new();
            extra.insert("bucket".to_string(), "filen".to_string());
            extra.insert(key.to_string(), "filen-desktop-s3".to_string());
            let cfg = s3_cfg(extra);
            assert!(
                cfg.skip_dir_markers,
                "{key} must skip directory markers on filen-desktop-s3"
            );
            assert!(!cfg.needs_dir_marker());
        }
    }

    #[test]
    fn blank_provider_id_does_not_hide_the_filen_preset() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "filen".to_string());
        extra.insert("provider_id".to_string(), "   ".to_string());
        extra.insert(
            "_aeroftp_s3_provider_id".to_string(),
            "filen-desktop-s3".to_string(),
        );
        let cfg = s3_cfg(extra);
        assert!(
            cfg.skip_dir_markers,
            "a blank provider_id must not hide filen-desktop-s3"
        );
        assert!(!cfg.needs_dir_marker());
    }

    /// #368: only the Filen Desktop preset is the local bridge whose figures
    /// need the note. A custom profile that merely skips markers (any
    /// `rclone serve s3`) is not Filen Desktop, and an explicit
    /// `s3_dir_markers=true` does not stop the preset from being one.
    #[test]
    fn only_the_filen_desktop_preset_is_the_filen_bridge() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "filen".to_string());
        extra.insert("s3_dir_markers".to_string(), "false".to_string());
        assert!(!s3_cfg(extra.clone()).filen_desktop_bridge);
        extra.insert("provider_id".to_string(), "filen-desktop-s3".to_string());
        extra.insert("s3_dir_markers".to_string(), "true".to_string());
        assert!(s3_cfg(extra).filen_desktop_bridge);
    }

    #[test]
    fn other_s3_presets_keep_directory_markers() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        extra.insert("provider_id".to_string(), "amazon-s3".to_string());
        let cfg = s3_cfg(extra);
        assert!(!cfg.skip_dir_markers);
        assert!(cfg.needs_dir_marker());
    }

    #[test]
    fn s3_dir_markers_false_skips_and_true_restores_them() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        extra.insert("s3_dir_markers".to_string(), "false".to_string());
        assert!(
            s3_cfg(extra.clone()).skip_dir_markers,
            "an explicit false skips markers on any preset"
        );
        extra.insert("provider_id".to_string(), "filen-desktop-s3".to_string());
        extra.insert("s3_dir_markers".to_string(), "true".to_string());
        let cfg = s3_cfg(extra);
        assert!(
            !cfg.skip_dir_markers,
            "an explicit true writes markers even on filen-desktop-s3"
        );
        assert!(cfg.needs_dir_marker());
    }

    #[test]
    fn test_is_walkable_dir_refuses_symlinks() {
        // A plain directory is walkable.
        let mut dir = RemoteEntry::directory("d".into(), "/d".into());
        assert!(dir.is_walkable_dir());

        // A symlink-to-directory is reported as a directory (callers render
        // it) but must never be descended into: a link to `..` cycles.
        dir.is_symlink = true;
        assert!(dir.is_dir);
        assert!(!dir.is_walkable_dir());

        // Files are never walkable, symlink or not.
        let mut file = RemoteEntry::file("f".into(), "/f".into(), 10);
        assert!(!file.is_walkable_dir());
        file.is_symlink = true;
        assert!(!file.is_walkable_dir());
    }
}

#[cfg(test)]
mod s3_config_telnyx_credential_tests {
    use super::*;
    use secrecy::ExposeSecret;

    fn config(provider_id: Option<&str>, username: &str, password: &str) -> ProviderConfig {
        let mut extra = std::collections::HashMap::new();
        extra.insert("bucket".to_string(), "data".to_string());
        if let Some(id) = provider_id {
            extra.insert("provider_id".to_string(), id.to_string());
        }
        ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::S3,
            host: "us-central-1.telnyxcloudstorage.com".to_string(),
            port: None,
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            initial_path: None,
            extra,
        }
    }

    #[test]
    fn telnyx_signs_with_the_api_key_from_the_secret_not_the_label() {
        let cfg =
            S3Config::from_provider_config(&config(Some("telnyx"), "label", " KEY123 ")).unwrap();
        assert_eq!(cfg.access_key_id, "KEY123");
        assert_ne!(cfg.secret_access_key.expose_secret(), "KEY123");
        assert_eq!(
            cfg.secret_access_key.expose_secret(),
            TELNYX_PLACEHOLDER_SECRET
        );
    }

    #[test]
    fn a_telnyx_profile_without_a_secret_signs_with_its_username() {
        let cfg = S3Config::from_provider_config(&config(Some("telnyx"), "KEY123", "  ")).unwrap();
        assert_eq!(cfg.access_key_id, "KEY123");
        assert_eq!(
            cfg.secret_access_key.expose_secret(),
            TELNYX_PLACEHOLDER_SECRET
        );
    }

    /// Review B2, B3, B5: the key goes first wherever it is. A URL
    /// (`s3://KEY:anything@host`) and `profile-add` put it in `username`,
    /// next to a secret Telnyx ignores.
    #[test]
    fn a_telnyx_key_in_the_username_wins_over_a_dummy_secret() {
        for provider_id in [None, Some("custom-s3"), Some("telnyx")] {
            let cfg =
                S3Config::from_provider_config(&config(provider_id, "KEY123", "anything")).unwrap();
            assert_eq!(cfg.access_key_id, "KEY123", "{provider_id:?}");
        }
    }

    /// The requests go to `endpoint`, whatever the preset or the host say: the
    /// key is read out of the secret only for an address that is Telnyx's.
    #[test]
    fn a_telnyx_key_goes_only_to_a_telnyx_address() {
        for (username, password) in [("label", "KEY123"), ("KEY123", "anything")] {
            let mut preset = config(Some("telnyx"), username, password);
            preset
                .extra
                .insert("endpoint".into(), "https://s3.example.com".into());
            match S3Config::from_provider_config(&preset) {
                Err(ProviderError::InvalidConfig(message)) => {
                    assert!(message.contains("telnyxcloudstorage.com"), "{message}");
                    assert!(!message.contains("KEY123"), "{message}");
                }
                other => panic!("{username}: {:?}", other.map(|c| c.endpoint)),
            }
        }
        // The host names Telnyx, but the explicit endpoint is where it goes.
        let mut custom = config(Some("custom-s3"), "label", "KEY123");
        custom
            .extra
            .insert("endpoint".into(), "https://s3.example.com".into());
        let cfg = S3Config::from_provider_config(&custom).unwrap();
        assert_eq!(cfg.access_key_id, "label");
        // The bare domain is Telnyx's too, with the same protection.
        let mut apex = config(Some("custom-s3"), "label", "KEY123");
        apex.host = "telnyxcloudstorage.com".to_string();
        let cfg = S3Config::from_provider_config(&apex).unwrap();
        assert_eq!(cfg.access_key_id, "KEY123");
        let limits = crate::providers::s3_vendor_limits::S3VendorLimits::for_endpoint(
            cfg.endpoint.as_deref(),
        );
        assert!(limits.access_key_is_secret && !limits.presigned_urls);
    }

    #[test]
    fn other_s3_profiles_keep_username_and_password() {
        for provider_id in [None, Some("custom-s3"), Some("wasabi")] {
            let mut other = config(provider_id, "AKID", "secret");
            other.host = "s3.example.com".to_string();
            let cfg = S3Config::from_provider_config(&other).unwrap();
            assert_eq!(cfg.access_key_id, "AKID", "{provider_id:?}");
            assert_eq!(
                cfg.secret_access_key.expose_secret(),
                "secret",
                "{provider_id:?}"
            );
        }
    }
}

#[cfg(test)]
mod s3_endpoint_port_tests {
    use super::normalize_s3_endpoint;

    /// Resolving the S3 endpoint logs which fields are set, never their text:
    /// a query parameter in the server field or in the explicit endpoint
    /// stays out of the debug log.
    #[test]
    fn s3_endpoint_resolution_logs_no_server_or_endpoint_text() {
        #[derive(Clone, Default)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for Capture {
            type Writer = Capture;
            fn make_writer(&'writer self) -> Self::Writer {
                self.clone()
            }
        }
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(capture.clone())
            .finish();
        let _guard = crate::log_capture::set_default(subscriber);
        let mut extra = std::collections::HashMap::new();
        extra.insert(
            "endpoint".to_string(),
            "https://gw.example.test/?sig=endpoint-query-marker".to_string(),
        );
        let config = super::ProviderConfig {
            name: "test".to_string(),
            provider_type: super::ProviderType::S3,
            host: "gw.example.test/?token=server-query-marker".to_string(),
            port: None,
            username: None,
            password: None,
            initial_path: None,
            extra,
        };
        let (endpoint, _) = super::s3_endpoint_and_path_style(&config);
        assert!(endpoint.is_some());
        let logged = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("explicit_endpoint_set=true"), "{logged}");
        assert!(!logged.contains("server-query-marker"), "{logged}");
        assert!(!logged.contains("endpoint-query-marker"), "{logged}");
        assert!(!logged.contains("gw.example.test"), "{logged}");
    }

    #[test]
    fn schemeless_s3_endpoint_with_a_path_gets_the_port_in_the_authority() {
        // Appended after `host/path`, the port read as part of the path and
        // the connection went to port 80.
        assert_eq!(
            normalize_s3_endpoint("minio.example.com/storage", Some(9000)),
            "http://minio.example.com:9000/storage"
        );
        assert_eq!(
            normalize_s3_endpoint("minio.example.com", Some(9000)),
            "http://minio.example.com:9000"
        );
        assert_eq!(
            normalize_s3_endpoint("s3.example.com", Some(443)),
            "https://s3.example.com"
        );
    }
}

#[cfg(test)]
mod destination_digest_tests {
    use super::{
        destination_digest, fold_endpoint_case, ProviderConfig, ProviderType,
        DESTINATION_DIGEST_VERSION,
    };
    use std::collections::HashMap;

    fn dav(host: &str, port: Option<u16>, extra: &[(&str, &str)]) -> ProviderConfig {
        ProviderConfig {
            name: "t".to_string(),
            provider_type: ProviderType::WebDav,
            host: host.to_string(),
            port,
            username: Some("alice".to_string()),
            password: Some("pw-one".to_string()),
            initial_path: Some("/".to_string()),
            extra: extra
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        }
    }

    fn digest(config: &ProviderConfig) -> Option<String> {
        config
            .destination_parts(Some(false))
            .map(|p| destination_digest(&p))
    }

    /// Two collections of one host, with the same login, port and start
    /// folder, are two destinations; a `base_path` the host's own path makes
    /// unused changes nothing; a trailing slash changes nothing; a secret is
    /// not part of it, and no URL or login shows in the digest.
    #[test]
    fn a_destination_digest_names_the_collection_and_keeps_secrets_out() {
        let a = digest(&dav("http://h.example:8080", None, &[("base_path", "/A")])).unwrap();
        let b = digest(&dav("http://h.example:8080", None, &[("base_path", "/B")])).unwrap();
        assert_ne!(a, b, "two collections of one host");
        assert_eq!(
            a,
            digest(&dav("http://h.example:8080", None, &[("base_path", "/A/")])).unwrap(),
            "a trailing slash is the same collection"
        );
        assert_eq!(
            digest(&dav(
                "http://h.example:8080/dav",
                None,
                &[("base_path", "/A")]
            )),
            digest(&dav(
                "http://h.example:8080/dav",
                None,
                &[("base_path", "/B")]
            )),
            "a base path the host's own path overrides opens nothing else"
        );
        let mut other_password = dav("http://h.example:8080", None, &[("base_path", "/A")]);
        other_password.password = Some("pw-two".to_string());
        assert_eq!(
            Some(a.clone()),
            digest(&other_password),
            "a password is no destination"
        );
        let with_token = dav(
            "http://h.example:8080",
            None,
            &[("base_path", "/A"), ("session_token", "tok-1")],
        );
        assert_eq!(
            Some(a.clone()),
            digest(&with_token),
            "a secret option is no destination"
        );
        let mut other_login = dav("http://h.example:8080", None, &[("base_path", "/A")]);
        other_login.username = Some("bob".to_string());
        assert_ne!(Some(a.clone()), digest(&other_login), "another account");
        assert!(
            a.starts_with(&format!("{DESTINATION_DIGEST_VERSION}:")),
            "{a}"
        );
        for leak in ["h.example", "alice", "pw-one", "/A"] {
            assert!(!a.contains(leak), "{leak} shows in {a}");
        }
        // A configuration that opens nothing has no destination.
        assert!(dav("2001:db8::1", None, &[])
            .destination_parts(Some(false))
            .is_none());
    }

    /// CR13 round 2, #14: the preset's port is the effective port of a
    /// field left 0 or blank, and the scheme follows it, so on the Filen
    /// Desktop preset 0 opens `:1900` and 443 opens the TLS port: two
    /// destinations. 0 and 1900 are one (control), and so are two 443.
    #[test]
    fn a_zero_port_on_a_preset_is_the_presets_port() {
        let filen = |port: Option<u16>| {
            digest(&dav(
                "local.webdav.filen.io",
                port,
                &[("provider_id", "filen-desktop-webdav")],
            ))
        };
        assert_ne!(filen(Some(0)), filen(Some(443)), "0 is 1900 here, not 443");
        assert_ne!(filen(None), filen(Some(443)));
        assert_eq!(
            filen(Some(0)),
            filen(Some(1900)),
            "control: 0 is the preset's 1900"
        );
        assert_eq!(filen(Some(443)), filen(Some(443)));
        assert!(filen(Some(0)).is_some());
    }

    /// The other providers: a bucket or a container is part of it.
    #[test]
    fn a_bucket_is_part_of_the_destination() {
        let s3 = |bucket: &str| {
            let mut config = dav("s3.example.test", Some(443), &[("bucket", bucket)]);
            config.provider_type = ProviderType::S3;
            digest(&config)
        };
        assert_ne!(s3("one"), s3("two"));
        assert_eq!(s3("one"), s3("one"));
    }

    /// The non-secret options name where a provider lands beyond its host: an
    /// Azure container is part of the destination, while a secret option is
    /// read by nobody and changes nothing (the S3 bucket is pinned through the
    /// S3 endpoint above, so this pins the options of every other provider).
    #[test]
    fn a_container_option_is_part_of_the_destination_and_a_secret_is_not() {
        let azure = |extra: &[(&str, &str)]| {
            let mut config = dav("account.blob.example.test", Some(443), extra);
            config.provider_type = ProviderType::Azure;
            digest(&config)
        };
        let one = azure(&[("container", "one")]);
        assert!(one.is_some());
        assert_ne!(one, azure(&[("container", "two")]), "another container");
        assert_ne!(one, azure(&[]), "no container");
        assert_eq!(one, azure(&[("container", "one")]), "control");
        assert_eq!(
            one,
            azure(&[("container", "one"), ("access_key_secret", "s1")]),
            "a secret option is not part of it"
        );
    }

    fn s3_at(host: &str, extra: &[(&str, &str)]) -> ProviderConfig {
        let mut all = vec![("bucket", "archive")];
        all.extend_from_slice(extra);
        let mut config = dav(host, Some(443), &all);
        config.provider_type = ProviderType::S3;
        config
    }

    /// CR13 round 2 (second report), B1: an S3 gateway with a path of its own
    /// is told apart by the case of that path, which the provider keeps
    /// (`/Team` and `/team` are two gateways); the case of the DNS name, the
    /// scheme the port implies, a trailing slash and the host an explicit
    /// endpoint overrides are not part of it. The class: no provider's server
    /// field loses the case of its path.
    #[test]
    fn an_s3_gateway_path_is_part_of_the_destination_and_the_dns_case_is_not() {
        let at = |host: &str, extra: &[(&str, &str)]| digest(&s3_at(host, extra));
        let team = at("https://gateway.example/Team", &[]);
        assert!(team.is_some());
        assert_ne!(team, at("https://gateway.example/team", &[]), "path case");
        assert_ne!(team, at("https://gateway.example/Other", &[]), "path");
        assert_eq!(team, at("https://GATEWAY.Example/Team", &[]), "DNS case");
        assert_eq!(team, at("HTTPS://gateway.example/Team", &[]), "scheme case");
        assert_eq!(
            team,
            at("gateway.example/Team", &[]),
            "scheme the port implies"
        );
        assert_eq!(
            team,
            at("https://gateway.example/Team/", &[]),
            "trailing slash"
        );
        assert_ne!(team, at("https://gateway.example:8443/Team", &[]), "port");

        // An explicit endpoint is what the provider opens: the host field
        // beside it is not, its own path case is.
        let explicit = |host: &str, endpoint: &str| at(host, &[("endpoint", endpoint)]);
        assert_eq!(
            explicit("one.example", "https://gw.example/Team"),
            explicit("two.example/Other", "https://gw.example/Team"),
            "the host an endpoint overrides"
        );
        assert_eq!(
            explicit("x", "https://GW.example/Team"),
            explicit("x", "https://gw.example/Team"),
            "control: the endpoint with the DNS case only changed"
        );
        assert_ne!(
            explicit("x", "https://gw.example/Team"),
            explicit("x", "https://gw.example/team"),
            "the endpoint's path case"
        );

        // The effective bucket, region and path style, as the MCP reads them.
        assert_eq!(
            team,
            at("https://gateway.example/Team", &[("region", "us-east-1")])
        );
        assert_ne!(
            team,
            at("https://gateway.example/Team", &[("region", "eu-west-1")])
        );
        assert_ne!(
            team,
            at("https://gateway.example/Team", &[("path_style", "false")])
        );
        assert_ne!(
            team,
            at("https://gateway.example/Team", &[("bucket", "other")])
        );

        // A configuration the provider refuses opens nothing.
        let mut nameless = s3_at("https://gateway.example/Team", &[]);
        nameless.extra.remove("bucket");
        assert!(nameless.destination_parts(Some(false)).is_none());

        // The other providers keep the path case of their server field too.
        let sftp = |host: &str| {
            let mut config = dav(host, Some(22), &[]);
            config.provider_type = ProviderType::Sftp;
            digest(&config)
        };
        assert_ne!(sftp("files.example/Team"), sftp("files.example/team"));
        assert_eq!(sftp("Files.EXAMPLE/Team"), sftp("files.example/Team"));
        assert_eq!(sftp("files.example/Team/"), sftp("files.example/Team"));

        assert_eq!(
            fold_endpoint_case("HTTPS://User:Pw@Host.EXAMPLE:8443/Path/Q?A=B#Frag"),
            "https://User:Pw@host.example:8443/Path/Q?A=B#Frag"
        );
        assert_eq!(fold_endpoint_case("Host/Path"), "host/Path");
        assert_eq!(fold_endpoint_case("host?u=HTTP://X"), "host?u=HTTP://X");
    }

    /// CR13 round 2 (second report), B2: a WebDAV address is one destination
    /// only in the mode its connect found. A file at `/item` and a folder at
    /// `/item/` are two resources although the folder digest trims the slash;
    /// the same URL in another mode is another destination; two folders one
    /// slash apart are one; a connection not made yet equals no known mode.
    #[test]
    fn a_webdav_address_is_one_destination_only_in_the_mode_it_serves() {
        let at = |base: &str, mode: Option<bool>| {
            dav("http://h.example:8080", None, &[("base_path", base)])
                .destination_parts(mode)
                .map(|p| destination_digest(&p))
        };
        assert!(at("/item", Some(false)).is_some());
        assert_eq!(
            at("/item", Some(false)),
            at("/item/", Some(false)),
            "folder, folder"
        );
        assert_ne!(at("/item", Some(false)), at("/other", Some(false)));
        assert_ne!(
            at("/item", Some(true)),
            at("/item/", Some(false)),
            "file, then folder"
        );
        assert_ne!(
            at("/item/", Some(true)),
            at("/item", Some(false)),
            "file at the slash"
        );
        assert_ne!(
            at("/item", Some(false)),
            at("/item/", Some(true)),
            "folder, then file"
        );
        assert_ne!(
            at("/item", Some(true)),
            at("/item", Some(false)),
            "one URL, two modes"
        );
        assert_ne!(
            at("/item", Some(true)),
            at("/item/", Some(true)),
            "file, file"
        );
        assert_eq!(at("/item", Some(true)), at("/item", Some(true)), "control");
        assert_ne!(
            at("/item", None),
            at("/item/", None),
            "not made: as written"
        );
        assert_eq!(at("/item", None), at("/item", None), "control");
        assert_ne!(
            at("/item", None),
            at("/item", Some(false)),
            "not made is no mode"
        );
        assert_ne!(
            at("/item", None),
            at("/item", Some(true)),
            "not made is no mode"
        );
        // A query and a fragment stay as written in every mode.
        let query = |host: &str, mode: Option<bool>| {
            dav(host, None, &[])
                .destination_parts(mode)
                .map(|p| destination_digest(&p))
        };
        assert_ne!(
            query("http://h.example:8080/dav?view=x/", Some(false)),
            query("http://h.example:8080/dav?view=x", Some(false))
        );
        assert_eq!(
            query("HTTP://H.example:8080/dav/?view=x", Some(false)),
            query("http://h.example:8080/dav?view=x", Some(false)),
            "control: the folder's slash and the DNS case"
        );
    }
}
