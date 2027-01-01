// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Import/export server profiles from a Kopia `repository.config`.
//!
//! Fase 3 (APPENDIX-BRIDGE, backup-repo track). A Kopia repository is an
//! encrypted backup repository, not a plain transfer endpoint. The bridge
//! value here is **backend reuse**: we extract the underlying storage
//! (S3/B2/SFTP/WebDAV) the repo lives on and create a normal AeroFTP
//! `ServerProfileExport`, so AeroVault/AeroSync can point at the same
//! storage the user already backs up to.
//!
//! Source JSON shape (Kopia `repository.config`):
//! ```json
//! { "storage": { "type": "s3",
//!   "config": { "bucket":"b","endpoint":"s3.x.com","accessKeyID":"AK",
//!               "secretAccessKey":"SK","sessionToken":"","region":"us-east-1",
//!               "prefix":"kopia/" } } }
//! ```
//! `storage.type` is one of `s3 | b2 | gcs | azureBlob | sftp | webdav |
//! filesystem`.
//!
//! ## Secret policy (this module)
//! | source                     | handling                                              |
//! |----------------------------|-------------------------------------------------------|
//! | s3 secretAccessKey (plain) | populate `credential`                                 |
//! | b2 key (plain)             | populate `credential`                                 |
//! | webdav password (plain)    | populate `credential`                                 |
//! | sftp keyfile (referenced)  | `credential=None`, `options.private_key_path = path`, |
//! |                            | `has_stored_credential=Some(false)`                   |
//! | gcs / azureBlob            | skipped, reason "OAuth/SAS backend not bridgeable"    |
//! | filesystem                 | skipped, reason "local filesystem, not a server"      |
//!
//! Imported plaintext secrets are re-stored in the AeroFTP AES-256-GCM
//! vault, upgrading them from a plaintext config file to authenticated
//! encryption.
//!
//! ## Honest caveat about export
//! `export_kopia` emits ONLY the storage-connection block consumable by
//! `kopia repository connect from-config --file <out>`. It is NOT a full
//! Kopia `repository.config`: a real repo also carries crypto/format
//! parameters (encryption algorithm, splitter, hashing, ECC) that AeroFTP
//! does not possess and cannot reconstruct. This is the storage handle,
//! not the repository. The secret is written in plaintext inside the
//! `config` block, so the file is created with `atomic_write_600`.
//!
//! Kopia connects to exactly ONE repository, so `export_kopia` emits ONE
//! `repository.config`. If multiple profiles are supplied, only the first
//! is exported (documented; zero profiles is an error).

use crate::profile_export::ServerProfileExport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ============ Source JSON model ============

#[derive(serde::Deserialize)]
struct KopiaConfig {
    storage: KopiaStorage,
}

#[derive(serde::Deserialize)]
struct KopiaStorage {
    #[serde(rename = "type")]
    kind: String,
    config: serde_json::Value,
}

// ============ Public result types ============

/// A Kopia storage backend that could not be bridged.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KopiaSkippedRemote {
    pub name: String,
    pub kind: String,
    pub reason: String,
}

/// Result of importing a Kopia `repository.config`.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KopiaImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<KopiaSkippedRemote>,
    pub source_path: String,
    pub total_remotes: usize,
}

// ============ Default config path detection ============

/// Returns the default Kopia `repository.config` path for the platform.
///
/// Mirrors `rclone_import::default_rclone_config_path`: env override first
/// (`KOPIA_CONFIG_PATH`), then the per-OS default. Kopia has no stable
/// "print config path" subcommand, so there is no tool-output probe step.
pub fn default_kopia_config_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("KOPIA_CONFIG_PATH") {
        let p = PathBuf::from(&path);
        if p.exists() {
            return Some(p);
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let path = PathBuf::from(home).join(".config/kopia/repository.config");
            if path.exists() {
                return Some(path);
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let path = PathBuf::from(xdg).join("kopia/repository.config");
            if path.exists() {
                return Some(path);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let path =
                PathBuf::from(home).join("Library/Application Support/kopia/repository.config");
            if path.exists() {
                return Some(path);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let path = PathBuf::from(local).join("kopia\\repository.config");
            if path.exists() {
                return Some(path);
            }
        }
    }

    None
}

// ============ Import ============

/// Outcome of mapping one Kopia storage block.
enum Mapped {
    /// A usable profile.
    Server(Box<ServerProfileExport>),
    /// A backend we intentionally do not bridge, with a reason.
    Skipped(String),
}

/// Map a parsed Kopia config into either a profile or a skip reason.
fn map_storage(kind: &str, config: &serde_json::Value) -> Mapped {
    let mut s3_port = None;
    let g = |k: &str| {
        config
            .get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };

    use crate::bridge_shared::{
        default_port_for, endpoint_url_without_secrets, json_map, map_s3_provider_from_endpoint,
        try_endpoint_host, uuid_v4,
    };

    let (protocol, provider_id, host, username, credential, key_ref, mut opts) = match kind {
        "s3" => {
            let ep = g("endpoint").unwrap_or_default();
            let ep_trimmed = ep.trim();
            // Kopia's endpoint is `host[:port]` (or a URL) and its scheme is
            // the `doNotUseTLS` flag; carry both as the profile's endpoint URL,
            // or a cleartext endpoint would come back as HTTPS. If an explicit
            // endpoint is refused as invalid or ambiguous, skip instead of
            // silently dropping it to an empty host.
            let ep_host = if ep_trimmed.is_empty() {
                String::new()
            } else {
                match try_endpoint_host(ep_trimmed) {
                    Some(h) if !h.is_empty() => h,
                    _ => {
                        return Mapped::Skipped(
                            "Kopia S3 endpoint is invalid or ambiguous".to_string(),
                        );
                    }
                }
            };
            if let Some((_, port)) = crate::bridge_shared::split_host_port(&ep_host) {
                s3_port = port.map(u32::from);
            }
            let ep_lower = ep_trimmed.to_ascii_lowercase();
            let aws = map_s3_provider_from_endpoint(&ep_host) == "amazon-s3";
            let no_tls = config
                .get("doNotUseTLS")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let https =
                ep_lower.starts_with("https://") || (!ep_lower.starts_with("http://") && !no_tls);
            let default_aws_transport = aws
                && https
                && s3_port.unwrap_or(443) == 443
                && crate::bridge_shared::split_endpoint(ep_trimmed)
                    .is_some_and(|parts| parts.path.is_empty());
            let endpoint_url = if ep_host.is_empty() || default_aws_transport {
                None
            } else if ep_lower.starts_with("http://") || ep_lower.starts_with("https://") {
                endpoint_url_without_secrets(ep_trimmed).map(|u| {
                    let normalized = if let Some((scheme, rest)) = u.split_once("://") {
                        format!("{}://{}", scheme.to_ascii_lowercase(), rest)
                    } else {
                        u
                    };
                    normalized.trim_end_matches('/').to_string()
                })
            } else {
                Some(format!(
                    "{}://{}",
                    if no_tls { "http" } else { "https" },
                    ep_host
                ))
            };
            (
                "s3",
                Some(map_s3_provider_from_endpoint(&ep).to_string()),
                ep_host,
                g("accessKeyID").unwrap_or_default(),
                g("secretAccessKey"),
                None,
                json_map(&[
                    ("bucket", g("bucket")),
                    ("prefix", g("prefix")),
                    ("region", g("region")),
                    ("sessionToken", g("sessionToken")),
                    ("pathStyle", aws.then(|| "false".to_string())),
                    ("endpoint", endpoint_url),
                ]),
            )
        }
        "b2" => (
            "s3",
            Some("backblaze-b2".to_string()),
            String::new(),
            g("keyID").unwrap_or_default(),
            g("key"),
            None,
            json_map(&[("bucket", g("bucket"))]),
        ),
        "sftp" => {
            // SSH key is referenced by path only; no key bytes are copied.
            let keyfile = g("keyfile").filter(|s| !s.is_empty());
            (
                "sftp",
                None,
                g("host").unwrap_or_default(),
                g("username").unwrap_or_default(),
                None,
                keyfile.clone(),
                json_map(&[("path", g("path")), ("private_key_path", keyfile)]),
            )
        }
        // The WebDAV host keeps the whole URL: the repository lives under its
        // path (`/remote.php/dav/files/<user>/...`), which a bare host drops.
        "webdav" => (
            "webdav",
            Some("custom-webdav".to_string()),
            g("url")
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/')
                .to_string(),
            g("username").unwrap_or_default(),
            g("password"),
            None,
            json_map(&[]),
        ),
        "gcs" | "azureblob" => {
            return Mapped::Skipped("OAuth/SAS backend not bridgeable".to_string());
        }
        "filesystem" => {
            return Mapped::Skipped("local filesystem, not a server".to_string());
        }
        other => {
            let safe_kind = crate::bridge_shared::sanitize_warning_name(other, "unknown");
            return Mapped::Skipped(format!("unsupported kopia storage type: {safe_kind}"));
        }
    };

    opts.insert(
        "repo_kind".to_string(),
        serde_json::Value::String("kopia".to_string()),
    );

    // SSH key referenced -> mark credential absent but recoverable via key.
    let has_stored_credential = if protocol == "sftp" && key_ref.is_some() {
        Some(false)
    } else {
        None
    };

    Mapped::Server(Box::new(ServerProfileExport {
        id: format!("kopia-{}-{}", kind, &uuid_v4()[..8]),
        name: format!("Kopia ({kind})"),
        host,
        // Kopia's SFTP storage carries its own port; the others address a URL.
        port: config
            .get("port")
            .and_then(|v| v.as_u64())
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| protocol == "sftp" && *p > 0)
            .or(s3_port)
            .unwrap_or_else(|| default_port_for(protocol)),
        username,
        protocol: Some(protocol.to_string()),
        initial_path: None,
        local_initial_path: None,
        color: None,
        last_connected: None,
        options: Some(serde_json::Value::Object(opts)),
        provider_id,
        credential,
        has_stored_credential,
        public_url_base: None,
        ..Default::default()
    }))
}

/// Import the backend of a Kopia `repository.config`.
///
/// A `repository.config` describes exactly one repository, hence at most
/// one profile (`total_remotes` is always 1). `gcs`/`azureBlob`/
/// `filesystem` backends are reported in `skipped` rather than failing the
/// whole import.
pub fn import_kopia(path: &Path) -> Result<KopiaImportResult, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read kopia config: {e}"))?;
    let kc: KopiaConfig =
        serde_json::from_str(&raw).map_err(|e| format!("parse kopia json: {e}"))?;

    let kind = kc.storage.kind.to_lowercase();
    let safe_kind = crate::bridge_shared::sanitize_warning_name(&kc.storage.kind, "unknown");
    let mut servers = Vec::new();
    let mut skipped = Vec::new();

    match map_storage(&kind, &kc.storage.config) {
        Mapped::Server(s) => servers.push(*s),
        Mapped::Skipped(reason) => skipped.push(KopiaSkippedRemote {
            name: format!("Kopia ({safe_kind})"),
            kind: safe_kind,
            reason,
        }),
    }

    Ok(KopiaImportResult {
        servers,
        skipped,
        source_path: path.display().to_string(),
        total_remotes: 1,
    })
}

// ============ Export ============

/// A server profile to export as a Kopia storage block.
///
/// Mirrors `rclone_import::RcloneExportServer` plus `initial_path` (the
/// sftp `path` lives there). The password is fetched from the vault by the
/// caller and passed in `passwords` keyed by `name`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KopiaExportServer {
    /// The profile's id: the key of its secret in the passwords map
    /// ([`crate::bridge_shared::export_secret`]).
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u32,
    pub username: String,
    pub protocol: Option<String>,
    pub options: Option<serde_json::Value>,
    pub provider_id: Option<String>,
    pub initial_path: Option<String>,
}

/// Build the Kopia storage block for a single profile.
fn storage_block(
    server: &KopiaExportServer,
    secret: Option<&str>,
) -> Result<serde_json::Value, String> {
    // The server the connection itself uses, never `host` read as a bare name.
    // Native B2 has its own storage type, which names no server.
    let native_b2 = crate::bridge_shared::is_native_b2(
        server.protocol.as_deref().unwrap_or(""),
        server.provider_id.as_deref(),
    );
    let endpoint = if native_b2 {
        None
    } else {
        crate::bridge_shared::resolve_export_endpoint(
            server.protocol.as_deref().unwrap_or(""),
            &server.host,
            server.port,
            &server.username,
            server.options.as_ref(),
            server.provider_id.as_deref(),
        )?
    };
    let opts = server.options.as_ref().and_then(|v| v.as_object());
    let get = |k: &str| {
        opts.and_then(|m| m.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    if server.protocol.as_deref() == Some("s3")
        && server
            .initial_path
            .as_deref()
            .is_some_and(|path| !path.is_empty() && path != "/")
    {
        return Err(
            "kopia export: an S3 initial path is not a repository prefix; set Kopia's prefix explicitly"
                .to_string(),
        );
    }

    let storage = match server.protocol.as_deref() {
        Some("s3") if native_b2 => {
            serde_json::json!({
                "type": "b2",
                "config": {
                    "bucket": get("bucket"),
                    "keyID": server.username,
                    "key": secret.unwrap_or(""),
                }
            })
        }
        Some("s3") => {
            // Kopia 0.22.3 passes `endpoint` directly to minio-go, which adds
            // the scheme itself and rejects non-root base paths.
            let (endpoint, no_tls) = match endpoint {
                Some(ep) if ep.path.is_empty() => (ep.authority(), !ep.is_tls()),
                Some(_) => {
                    return Err(
                        "kopia export: Kopia S3 endpoints cannot carry a base path".to_string()
                    );
                }
                None => ("s3.amazonaws.com".to_string(), false),
            };
            let region = crate::bridge_shared::s3_export_region(
                &server.host,
                server.options.as_ref(),
                server.provider_id.as_deref(),
            )
            .unwrap_or_else(|| get("region"));
            let mut config = serde_json::json!({
                "bucket": get("bucket"),
                "endpoint": endpoint,
                "accessKeyID": server.username,
                "secretAccessKey": secret.unwrap_or(""),
                "region": region,
                "prefix": get("prefix"),
            });
            if no_tls {
                config["doNotUseTLS"] = serde_json::Value::Bool(true);
            }
            // An STS profile exports its session token too: the import side
            // reads `sessionToken`, and dropping it here exported a config
            // that cannot authenticate while reporting success.
            let session_token = get("sessionToken");
            if !session_token.is_empty() {
                config["sessionToken"] = serde_json::Value::String(session_token);
            }
            serde_json::json!({ "type": "s3", "config": config })
        }
        Some("sftp") => serde_json::json!({
            "type": "sftp",
            "config": {
                "host": server.host,
                "port": server.port,
                "username": server.username,
                // The start folder, else the repository path an import kept.
                "path": server
                    .initial_path
                    .clone()
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| get("path")),
                "keyfile": get("private_key_path"),
            }
        }),
        Some("webdav") => serde_json::json!({
            "type": "webdav",
            "config": {
                // The server URL, then the profile's start folder: the
                // repository lives there, not at the WebDAV root.
                "url": endpoint
                    .map(|ep| {
                        match server
                            .initial_path
                            .as_deref()
                            .map(|p| p.trim_matches('/'))
                            .filter(|p| !p.is_empty())
                        {
                            Some(p) => format!("{}/{p}", ep.url()),
                            None => ep.url(),
                        }
                    })
                    .ok_or_else(|| "WebDAV profile has no server URL".to_string())?,
                "username": server.username,
                "password": secret.unwrap_or(""),
            }
        }),
        other => {
            return Err(format!(
                "kopia export: protocol {other:?} not a kopia storage type"
            ))
        }
    };

    Ok(serde_json::json!({ "storage": storage }))
}

/// Export ONE profile as a Kopia storage-connection JSON file.
///
/// Kopia connects to a single repository, so a `repository.config` carries
/// exactly one storage block. When `servers` holds more than one profile
/// the first is exported and every other one is reported as skipped, so no
/// profile disappears without a reason; an empty slice is an error.
///
/// The emitted file is the storage-connection block only (consumable by
/// `kopia repository connect from-config --file <out>`), NOT a full Kopia
/// repository config. The secret is written in plaintext inside `config`,
/// so the file is created via `atomic_write_600` (temp + rename, unix
/// 0600).
pub fn export_kopia(
    servers: &[KopiaExportServer],
    passwords: &HashMap<String, String>,
    out: &Path,
) -> Result<crate::bridge_shared::BridgeExportOutcome, String> {
    let server = servers
        .first()
        .ok_or_else(|| "kopia export: no profile supplied".to_string())?;

    let secret = crate::bridge_shared::export_secret(passwords, &server.id);
    let mut outcome = crate::bridge_shared::BridgeExportOutcome::default();
    match storage_block(server, secret) {
        Ok(doc) => {
            let body = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
            outcome.exported = 1;
            crate::bridge_shared::write_export(outcome.exported, out, &body)?;
        }
        Err(reason) => outcome.skip(&server.name, reason),
    }
    for extra in &servers[1..] {
        outcome.skip(
            &extra.name,
            format!(
                "a kopia config holds one repository and it went to \"{}\": \
                 export this profile on its own",
                crate::bridge_shared::sanitize_warning_name(&server.name, "Kopia profile")
            ),
        );
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backblaze_s3_and_native_b2_keep_their_backend_and_credentials() {
        for (kind, config, provider_id, key) in [
            (
                "s3",
                serde_json::json!({"endpoint":"s3.us-west-004.backblazeb2.com", "bucket":"bucket", "accessKeyID":"synthetic-id", "secretAccessKey":"synthetic-secret"}),
                "backblaze",
                "accessKeyID",
            ),
            (
                "b2",
                serde_json::json!({"bucket":"bucket", "keyID":"synthetic-id", "key":"synthetic-secret"}),
                "backblaze-b2",
                "keyID",
            ),
        ] {
            let input = serde_json::json!({"storage":{"type":kind, "config":config}});
            let imported = import_str(&input.to_string());
            let profile = &imported.servers[0];
            assert_eq!(profile.provider_id.as_deref(), Some(provider_id));
            assert_eq!(profile.username, "synthetic-id");
            assert_eq!(profile.credential.as_deref(), Some("synthetic-secret"));
            let export: KopiaExportServer =
                serde_json::from_value(serde_json::to_value(profile).unwrap()).unwrap();
            let block = storage_block(&export, Some("synthetic-secret")).unwrap();
            assert_eq!(block["storage"]["type"], kind);
            assert_eq!(block["storage"]["config"][key], "synthetic-id");
            let reimported = import_str(&block.to_string());
            let round_trip = &reimported.servers[0];
            assert_eq!(round_trip.provider_id.as_deref(), Some(provider_id));
            assert_eq!(round_trip.username, "synthetic-id");
            assert_eq!(round_trip.credential.as_deref(), Some("synthetic-secret"));
        }
    }

    fn import_str(json: &str) -> KopiaImportResult {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-kopia-{}.config",
            crate::bridge_shared::uuid_v4()
        ));
        std::fs::write(&tmp, json).unwrap();
        let r = import_kopia(&tmp).expect("import");
        std::fs::remove_file(&tmp).ok();
        r
    }

    #[test]
    fn test_parse_s3_full() {
        let cfg = r#"{ "storage": { "type": "s3", "config": {
            "bucket": "backups",
            "endpoint": "https://s3.wasabisys.com",
            "accessKeyID": "AKIAEXAMPLE",
            "secretAccessKey": "SECRETKEY",
            "sessionToken": "tok123",
            "region": "us-east-1",
            "prefix": "kopia/" } } }"#;
        let r = import_str(cfg);
        assert_eq!(r.total_remotes, 1);
        assert_eq!(r.servers.len(), 1);
        assert!(r.skipped.is_empty());
        let s = &r.servers[0];
        assert_eq!(s.protocol.as_deref(), Some("s3"));
        assert_eq!(s.provider_id.as_deref(), Some("wasabi"));
        assert_eq!(s.host, "s3.wasabisys.com");
        assert_eq!(s.port, 443);
        assert_eq!(s.username, "AKIAEXAMPLE");
        assert_eq!(s.credential.as_deref(), Some("SECRETKEY"));
        let o = s.options.as_ref().unwrap().as_object().unwrap();
        assert_eq!(o.get("bucket").unwrap(), "backups");
        assert_eq!(o.get("prefix").unwrap(), "kopia/");
        assert_eq!(o.get("region").unwrap(), "us-east-1");
        assert_eq!(o.get("sessionToken").unwrap(), "tok123");
        assert_eq!(o.get("repo_kind").unwrap(), "kopia");
    }

    #[test]
    fn aws_explicit_transport_is_preserved_and_default_stays_implicit() {
        let effective = |endpoint: &str| {
            let result = import_str(
                &serde_json::json!({
                    "storage": {"type": "s3", "config": {
                        "endpoint": endpoint,
                        "bucket": "photos",
                        "accessKeyID": "DEMOKEY",
                        "secretAccessKey": "demosecret"
                    }}
                })
                .to_string(),
            );
            assert_eq!(result.servers.len(), 1);
            let server = &result.servers[0];
            let mut extra = HashMap::new();
            crate::profile_loader::apply_profile_options(
                &mut extra,
                &serde_json::json!({"options": server.options}),
            );
            let config = crate::providers::types::S3Config::from_provider_config(
                &crate::providers::types::ProviderConfig {
                    name: server.name.clone(),
                    provider_type: crate::providers::types::ProviderType::S3,
                    host: server.host.clone(),
                    port: u16::try_from(server.port).ok(),
                    username: Some(server.username.clone()),
                    password: None,
                    initial_path: None,
                    extra,
                },
            )
            .unwrap();
            (server.port, config)
        };

        let (port, custom) = effective("http://s3.amazonaws.com:8080");
        assert_eq!(port, 8080);
        assert_eq!(
            custom.endpoint.as_deref(),
            Some("http://s3.amazonaws.com:8080")
        );
        assert!(!custom.path_style);

        let (_, default) = effective("https://s3.amazonaws.com");
        assert_eq!(default.endpoint, None);
        assert!(!default.path_style);
    }

    #[test]
    fn test_parse_b2() {
        let cfg = r#"{ "storage": { "type": "b2", "config": {
            "bucket": "my-b2-bucket", "keyID": "002abc", "key": "K00xyz" } } }"#;
        let r = import_str(cfg);
        let s = &r.servers[0];
        assert_eq!(s.protocol.as_deref(), Some("s3"));
        assert_eq!(s.provider_id.as_deref(), Some("backblaze-b2"));
        assert_eq!(s.host, "");
        assert_eq!(s.username, "002abc");
        assert_eq!(s.credential.as_deref(), Some("K00xyz"));
        let o = s.options.as_ref().unwrap().as_object().unwrap();
        assert_eq!(o.get("bucket").unwrap(), "my-b2-bucket");
        assert_eq!(o.get("repo_kind").unwrap(), "kopia");
    }

    /// An STS S3 profile exports its session token in the kopia s3 block: the
    /// import side reads `sessionToken`, so an export that drops it writes a
    /// config that cannot authenticate while reporting success.
    #[test]
    fn kopia_s3_block_carries_the_session_token_and_round_trips() {
        let cfg = r#"{ "storage": { "type": "s3", "config": {
            "bucket": "b", "endpoint": "s3.eu-west-1.amazonaws.com",
            "accessKeyID": "ASIAX", "secretAccessKey": "s3cret",
            "region": "eu-west-1", "sessionToken": "SESSION-TOK" } } }"#;
        let r = import_str(cfg);
        let profile = &r.servers[0];
        let export: KopiaExportServer =
            serde_json::from_value(serde_json::to_value(profile).unwrap()).unwrap();
        let block = storage_block(&export, Some("s3cret")).unwrap();
        assert_eq!(
            block["storage"]["config"]["sessionToken"].as_str(),
            Some("SESSION-TOK"),
            "the session token must survive the export: {block}"
        );
        // ...and the re-import reads it back as the profile's token.
        let reimported = import_str(&block.to_string());
        let o = reimported.servers[0]
            .options
            .as_ref()
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(
            o.get("sessionToken").and_then(|v| v.as_str()),
            Some("SESSION-TOK")
        );
        // A static profile (no token) gains no sessionToken key.
        let plain = KopiaExportServer {
            id: "static".to_string(),
            name: "static".to_string(),
            host: String::new(),
            port: 443,
            username: "AKIASTATIC".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({"region": "us-east-1"})),
            provider_id: Some("amazon-s3".to_string()),
            initial_path: None,
        };
        let block = storage_block(&plain, Some("s3cret")).unwrap();
        assert!(
            block["storage"]["config"].get("sessionToken").is_none(),
            "a static profile must not gain a sessionToken: {block}"
        );
    }

    #[test]
    fn test_parse_sftp_with_keyfile() {
        let cfg = r#"{ "storage": { "type": "sftp", "config": {
            "host": "nas.example.com", "username": "backup",
            "path": "/volume1/kopia", "keyfile": "/home/u/.ssh/id_ed25519" } } }"#;
        let r = import_str(cfg);
        let s = &r.servers[0];
        assert_eq!(s.protocol.as_deref(), Some("sftp"));
        assert_eq!(s.host, "nas.example.com");
        assert_eq!(s.port, 22);
        assert_eq!(s.username, "backup");
        // Secret policy: SSH key referenced -> no credential, key by path.
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
        let o = s.options.as_ref().unwrap().as_object().unwrap();
        assert_eq!(o.get("path").unwrap(), "/volume1/kopia");
        assert_eq!(
            o.get("private_key_path").unwrap(),
            "/home/u/.ssh/id_ed25519"
        );
    }

    #[test]
    fn test_parse_webdav() {
        let cfg = r#"{ "storage": { "type": "webdav", "config": {
            "url": "https://dav.example.com/remote.php/dav",
            "username": "alice", "password": "davpass" } } }"#;
        let r = import_str(cfg);
        let s = &r.servers[0];
        assert_eq!(s.protocol.as_deref(), Some("webdav"));
        assert_eq!(s.provider_id.as_deref(), Some("custom-webdav"));
        // The repository lives under the URL's path: a bare host would point
        // the profile at the server root.
        assert_eq!(s.host, "https://dav.example.com/remote.php/dav");
        assert_eq!(s.username, "alice");
        assert_eq!(s.credential.as_deref(), Some("davpass"));
    }

    #[test]
    fn test_gcs_skipped() {
        let cfg = r#"{ "storage": { "type": "gcs", "config": {
            "bucket": "gcs-bucket" } } }"#;
        let r = import_str(cfg);
        assert!(r.servers.is_empty());
        assert_eq!(r.skipped.len(), 1);
        assert_eq!(r.skipped[0].kind, "gcs");
        assert_eq!(r.skipped[0].reason, "OAuth/SAS backend not bridgeable");
    }

    #[test]
    fn credential_bearing_storage_type_is_sanitized_in_skip_report() {
        let result =
            import_str(r#"{ "storage": { "type": "ftp://alice:pw@host?token=x", "config": {} } }"#);

        assert!(result.servers.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].name, "Kopia (host)");
        assert_eq!(result.skipped[0].kind, "host");
        let serialized = serde_json::to_string(&result.skipped).unwrap();
        for secret in ["alice", "pw", "token=x"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn test_filesystem_skipped() {
        let cfg = r#"{ "storage": { "type": "filesystem", "config": {
            "path": "/mnt/backup" } } }"#;
        let r = import_str(cfg);
        assert!(r.servers.is_empty());
        assert_eq!(r.skipped.len(), 1);
        assert_eq!(r.skipped[0].kind, "filesystem");
        assert_eq!(r.skipped[0].reason, "local filesystem, not a server");
    }

    #[test]
    fn test_roundtrip_s3() {
        let cfg = r#"{ "storage": { "type": "s3", "config": {
            "bucket": "rt-bucket",
            "endpoint": "https://s3.us-east-1.amazonaws.com",
            "accessKeyID": "AKIART",
            "secretAccessKey": "RTSECRET",
            "region": "us-east-1",
            "prefix": "rt/" } } }"#;
        let r1 = import_str(cfg);
        let s1 = &r1.servers[0];

        let export = vec![KopiaExportServer {
            id: s1.id.clone(),
            name: s1.name.clone(),
            host: s1.host.clone(),
            port: s1.port,
            username: s1.username.clone(),
            protocol: s1.protocol.clone(),
            options: s1.options.clone(),
            provider_id: s1.provider_id.clone(),
            initial_path: s1.initial_path.clone(),
        }];
        let mut passwords = HashMap::new();
        passwords.insert(s1.id.clone(), s1.credential.clone().unwrap_or_default());

        let out = std::env::temp_dir().join(format!(
            "aeroftp-kopia-rt-{}.config",
            crate::bridge_shared::uuid_v4()
        ));
        let n = export_kopia(&export, &passwords, &out).expect("export");
        assert_eq!(n.exported, 1);
        assert!(n.skipped.is_empty());

        let r2 = import_kopia(&out).expect("reimport");
        std::fs::remove_file(&out).ok();
        let s2 = &r2.servers[0];

        // Metadata + secret idempotence.
        assert_eq!(s2.protocol.as_deref(), Some("s3"));
        assert_eq!(s2.provider_id.as_deref(), Some("amazon-s3"));
        assert_eq!(s2.host, s1.host);
        assert_eq!(s2.username, s1.username);
        assert_eq!(s2.credential.as_deref(), Some("RTSECRET"));
        let o2 = s2.options.as_ref().unwrap().as_object().unwrap();
        assert_eq!(o2.get("bucket").unwrap(), "rt-bucket");
        assert_eq!(o2.get("region").unwrap(), "us-east-1");
        assert_eq!(o2.get("prefix").unwrap(), "rt/");
    }

    #[test]
    fn test_roundtrip_b2() {
        let cfg = r#"{ "storage": { "type": "b2", "config": {
            "bucket": "b2-rt", "keyID": "002rt", "key": "K00rt" } } }"#;
        let r1 = import_str(cfg);
        let s1 = &r1.servers[0];

        let export = vec![KopiaExportServer {
            id: s1.id.clone(),
            name: s1.name.clone(),
            host: s1.host.clone(),
            port: s1.port,
            username: s1.username.clone(),
            protocol: s1.protocol.clone(),
            options: s1.options.clone(),
            provider_id: s1.provider_id.clone(),
            initial_path: s1.initial_path.clone(),
        }];
        let mut passwords = HashMap::new();
        passwords.insert(s1.id.clone(), "K00rt".to_string());

        let out = std::env::temp_dir().join(format!(
            "aeroftp-kopia-b2rt-{}.config",
            crate::bridge_shared::uuid_v4()
        ));
        export_kopia(&export, &passwords, &out).expect("export");
        let r2 = import_kopia(&out).expect("reimport");
        std::fs::remove_file(&out).ok();
        let s2 = &r2.servers[0];

        assert_eq!(s2.provider_id.as_deref(), Some("backblaze-b2"));
        assert_eq!(s2.username, "002rt");
        assert_eq!(s2.credential.as_deref(), Some("K00rt"));
        let o2 = s2.options.as_ref().unwrap().as_object().unwrap();
        assert_eq!(o2.get("bucket").unwrap(), "b2-rt");
    }

    #[test]
    fn test_secret_policy() {
        // s3 / b2 / webdav: credential populated from plaintext config.
        let s3 = import_str(
            r#"{"storage":{"type":"s3","config":{"endpoint":"https://s3.x.com","accessKeyID":"A","secretAccessKey":"S"}}}"#,
        );
        assert_eq!(s3.servers[0].credential.as_deref(), Some("S"));
        let b2 = import_str(r#"{"storage":{"type":"b2","config":{"keyID":"K","key":"KK"}}}"#);
        assert_eq!(b2.servers[0].credential.as_deref(), Some("KK"));
        let dav = import_str(
            r#"{"storage":{"type":"webdav","config":{"url":"https://d.x.com","username":"u","password":"p"}}}"#,
        );
        assert_eq!(dav.servers[0].credential.as_deref(), Some("p"));

        // sftp keyfile: credential None + private_key_path set.
        let sftp = import_str(
            r#"{"storage":{"type":"sftp","config":{"host":"h","username":"u","keyfile":"/k"}}}"#,
        );
        assert!(sftp.servers[0].credential.is_none());
        assert_eq!(sftp.servers[0].has_stored_credential, Some(false));
        let o = sftp.servers[0]
            .options
            .as_ref()
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(o.get("private_key_path").unwrap(), "/k");
    }

    #[test]
    fn test_export_empty_is_error() {
        let out = std::env::temp_dir().join("aeroftp-kopia-empty.config");
        let r = export_kopia(&[], &HashMap::new(), &out);
        assert!(r.is_err());
    }

    #[test]
    fn export_reports_an_s3_initial_path_instead_of_dropping_it() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("repository.config");
        let mut server: KopiaExportServer = serde_json::from_value(serde_json::json!({
            "id": "s3-start",
            "name": "S3 start folder",
            "host": "s3.amazonaws.com",
            "port": 443,
            "username": "DEMOKEY",
            "protocol": "s3",
            "providerId": "amazon-s3",
            "options": {"bucket": "media"},
            "initialPath": "/archive"
        }))
        .unwrap();

        let outcome = export_kopia(std::slice::from_ref(&server), &HashMap::new(), &out).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (0, 1));
        assert!(outcome.skipped[0].reason.contains("initial path"));
        assert!(!out.exists());

        server.initial_path = None;
        let control = export_kopia(&[server], &HashMap::new(), &out).unwrap();
        assert_eq!((control.exported, control.skipped.len()), (1, 0));
        assert!(out.exists());
    }

    #[test]
    fn an_early_refusal_still_reports_every_later_profile() {
        let profile = |name: &str, initial_path: Option<&str>| -> KopiaExportServer {
            serde_json::from_value(serde_json::json!({
                "id": name,
                "name": name,
                "host": "s3.amazonaws.com",
                "port": 443,
                "username": "DEMOKEY",
                "protocol": "s3",
                "providerId": "amazon-s3",
                "options": {"bucket": "media"},
                "initialPath": initial_path
            }))
            .unwrap()
        };
        let servers = [
            profile("unsupported", Some("/archive")),
            profile("later", None),
        ];
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("repository.config");

        let outcome = export_kopia(&servers, &HashMap::new(), &out).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (0, 2));
        assert_eq!(outcome.skipped[0].name, "unsupported");
        assert!(outcome.skipped[0].reason.contains("initial path"));
        assert_eq!(outcome.skipped[1].name, "later");
        assert!(outcome.skipped[1].reason.contains("one repository"));
        assert!(!out.exists());
    }

    #[test]
    fn test_default_path_env_override() {
        let dir = std::env::temp_dir().join(format!(
            "aeroftp-kopia-defpath-{}",
            crate::bridge_shared::uuid_v4()
        ));
        let cfgdir = dir.join("kopia");
        std::fs::create_dir_all(&cfgdir).unwrap();
        let cfg = cfgdir.join("repository.config");
        std::fs::write(&cfg, b"{}").unwrap();

        let _env = crate::test_env::lock();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_home = std::env::var("HOME").ok();
        let prev_kopia = std::env::var("KOPIA_CONFIG_PATH").ok();
        std::env::remove_var("KOPIA_CONFIG_PATH");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        std::env::set_var("HOME", &dir);

        let resolved = default_kopia_config_path();

        // restore
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        if let Some(v) = prev_kopia {
            std::env::set_var("KOPIA_CONFIG_PATH", v);
        }

        #[cfg(target_os = "linux")]
        assert_eq!(resolved.as_deref(), Some(cfg.as_path()));
        #[cfg(not(target_os = "linux"))]
        let _ = resolved;

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Of two profiles of one name (a list saved before names were unique),
    /// the one written is the first, and with its own secret: the map keyed
    /// by name gave it the second one's.
    #[test]
    fn of_two_profiles_of_one_name_the_one_written_has_its_own_secret() {
        let (servers, passwords) = crate::bridge_shared::two_profiles_named_lab::<KopiaExportServer>(
            serde_json::json!({"host": "", "port": 443, "username": "AKA", "protocol": "s3", "providerId": "minio", "options": {"endpoint": "https://a.example.com", "bucket": "tests", "region": "us-east-1"}}),
            serde_json::json!({"host": "", "port": 443, "username": "AKB", "protocol": "s3", "providerId": "minio", "options": {"endpoint": "https://b.example.com", "bucket": "tests", "region": "us-east-1"}}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repository.config");
        let outcome = export_kopia(&servers, &passwords, &path).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (1, 1));
        let back = import_kopia(&path).unwrap();
        assert_eq!(back.servers[0].username, "AKA");
        assert_eq!(back.servers[0].credential.as_deref(), Some("secret-a"));
    }

    #[test]
    fn s3_root_endpoints_export_bare_authorities_and_their_tls_mode() {
        let dir = tempfile::tempdir().unwrap();
        for (scheme, expected_no_tls) in [("http", true), ("https", false)] {
            let server: KopiaExportServer = serde_json::from_value(serde_json::json!({
                "id": scheme,
                "name": scheme,
                "host": "",
                "port": 9000,
                "username": "DEMOKEY",
                "protocol": "s3",
                "providerId": "custom-s3",
                "options": {
                    "endpoint": format!("{scheme}://objects.example.test:9000"),
                    "bucket": "backups"
                },
                "initialPath": null
            }))
            .unwrap();
            let out = dir.path().join(format!("{scheme}.config"));
            let outcome = export_kopia(&[server], &HashMap::new(), &out).unwrap();
            assert_eq!((outcome.exported, outcome.skipped.len()), (1, 0));
            let doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
            assert_eq!(
                doc["storage"]["config"]["endpoint"],
                "objects.example.test:9000"
            );
            if expected_no_tls {
                assert_eq!(doc["storage"]["config"]["doNotUseTLS"], true);
            } else {
                assert!(doc["storage"]["config"].get("doNotUseTLS").is_none());
            }
        }
    }

    #[test]
    fn s3_endpoint_with_base_path_preserves_import_and_refuses_export() {
        let dir = tempfile::tempdir().unwrap();

        let valid_path = dir.path().join("valid.config");
        let valid_cfg = serde_json::json!({
            "storage": {
                "type": "s3",
                "config": {
                    "bucket": "backups",
                    "endpoint": "https://objects.example.test:9000/team@east",
                    "accessKeyID": "AKIAATPATH",
                    "secretAccessKey": "secret-at-path"
                }
            }
        });
        std::fs::write(&valid_path, serde_json::to_string(&valid_cfg).unwrap()).unwrap();
        let res = import_kopia(&valid_path).expect("import valid endpoint with @ in path");
        assert_eq!(res.servers.len(), 1);
        assert!(res.skipped.is_empty());
        let srv = &res.servers[0];
        assert_eq!(srv.host, "objects.example.test:9000");
        let saved_ep = srv
            .options
            .as_ref()
            .and_then(|o| o.get("endpoint"))
            .and_then(|v| v.as_str())
            .expect("endpoint option present");
        assert_eq!(saved_ep, "https://objects.example.test:9000/team@east");
        let mut extra = HashMap::new();
        extra.insert("bucket".to_string(), "backups".to_string());
        extra.insert("endpoint".to_string(), saved_ep.to_string());
        let s3_cfg = crate::providers::types::S3Config::from_provider_config(
            &crate::providers::types::ProviderConfig {
                name: srv.name.clone(),
                provider_type: crate::providers::types::ProviderType::S3,
                host: srv.host.clone(),
                port: Some(srv.port as u16),
                username: Some(srv.username.clone()),
                password: srv.credential.clone(),
                initial_path: None,
                extra,
            },
        )
        .expect("S3Config builds for endpoint with @ in path");
        assert_eq!(
            s3_cfg.endpoint.as_deref(),
            Some("https://objects.example.test:9000/team@east")
        );

        let export = KopiaExportServer {
            id: srv.id.clone(),
            name: srv.name.clone(),
            host: srv.host.clone(),
            port: srv.port,
            username: srv.username.clone(),
            protocol: srv.protocol.clone(),
            options: srv.options.clone(),
            provider_id: srv.provider_id.clone(),
            initial_path: srv.initial_path.clone(),
        };
        let passwords = HashMap::from([(srv.id.clone(), "secret-at-path".to_string())]);
        let export_path = dir.path().join("roundtrip.config");
        std::fs::write(&export_path, b"unchanged").unwrap();
        let outcome = export_kopia(&[export], &passwords, &export_path).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (0, 1));
        assert!(outcome.skipped[0].reason.contains("base path"));
        assert_eq!(std::fs::read(&export_path).unwrap(), b"unchanged");

        let refused_path = dir.path().join("refused.config");
        let refused_cfg = serde_json::json!({
            "storage": {
                "type": "s3",
                "config": {
                    "bucket": "backups",
                    "endpoint": "https://alice:pa/ss@objects.example.test:9000",
                    "accessKeyID": "AKIAREFUSED",
                    "secretAccessKey": "secret-refused"
                }
            }
        });
        std::fs::write(&refused_path, serde_json::to_string(&refused_cfg).unwrap()).unwrap();
        let refused_res = import_kopia(&refused_path).expect("refused endpoint returns skipped");
        assert!(
            refused_res.servers.is_empty(),
            "refused explicit endpoint must not be imported with empty host"
        );
        assert_eq!(refused_res.skipped.len(), 1);
    }

    #[test]
    fn wasabi_export_writes_the_endpoint_region_and_keeps_custom_host_region() {
        for (stored, endpoint, expected_region, expected_authority) in [
            (
                "us-east-1",
                "https://s3.eu-central-1.wasabisys.com",
                "eu-central-1",
                "s3.eu-central-1.wasabisys.com",
            ),
            (
                "us-west-1",
                "https://s3.custom-proxy.example.test",
                "us-west-1",
                "s3.custom-proxy.example.test",
            ),
        ] {
            let server = KopiaExportServer {
                id: "w".to_string(),
                name: "wasabi".to_string(),
                host: String::new(),
                port: 443,
                username: "AKW".to_string(),
                protocol: Some("s3".to_string()),
                options: Some(serde_json::json!({
                    "bucket": "b", "region": stored, "endpoint": endpoint
                })),
                provider_id: Some("wasabi".to_string()),
                initial_path: None,
            };
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("repository.config");
            let outcome = export_kopia(
                &[server],
                &HashMap::from([("w".to_string(), "secret".to_string())]),
                &out,
            )
            .unwrap();
            assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
            let body = std::fs::read_to_string(&out).unwrap();
            assert_eq!(body.matches("\"region\"").count(), 1, "{body}");
            let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
            let config = &doc["storage"]["config"];
            assert_eq!(config["region"].as_str(), Some(expected_region), "{body}");
            assert_eq!(
                config["endpoint"].as_str(),
                Some(expected_authority),
                "{body}"
            );
        }
    }
}
