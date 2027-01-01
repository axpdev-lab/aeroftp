// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Import server profiles from Cyberduck `.duck` bookmarks (metadata only).
//!
//! Phase 1b of the profile bridge. Cyberduck stores each bookmark as an
//! Apple XML plist (`.duck`) holding host/port/user/protocol/path/region but
//! NEVER the password: the secret lives in the OS keychain (macOS Keychain,
//! Windows Credential Manager). The bridge therefore maps only the metadata
//! and the user re-enters the password after import. This is a lower
//! onboarding ROI than Phase 1a (the profile is not immediately usable), but
//! Cyberduck is the closest cloud userbase to AeroFTP and importing host,
//! protocol, region, bucket and path for dozens of bookmarks saves real work.
//!
//! Secret policy (mirror across every bridge module):
//!
//! | Source of secret              | Bridge policy                                  |
//! |-------------------------------|------------------------------------------------|
//! | plain/obfuscated in file      | populate `credential`                          |
//! | OS keychain (Cyberduck)       | `credential=None`, `has_stored_credential=Some(false)`, log "secret in OS keychain, re-enter" |
//! | OAuth token (gdrive/onedrive/dropbox) | profile NOT created; `skipped` reason "OAuth: provider-issued token, manual re-auth" |
//! | SSH key referenced            | `options.private_key_path`, no key bytes       |
//!
//! No `plist` crate: the bookmark plist is a regular subset, so the shared
//! `crate::bridge_shared::plist_field` scanner is used instead (repo policy:
//! no extra crate where a focused scanner suffices).

use crate::profile_export::ServerProfileExport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Informational note attached to every Cyberduck import: the bookmark file
/// never carries the password, so the user must re-enter it. Surfaced in the
/// CLI/UI alongside the imported profile count.
pub const CYBERDUCK_SECRET_NOTE: &str =
    "Cyberduck secrets live in the OS keychain: re-enter passwords after import";

// ============ Public API shapes (mirror rclone_import.rs) ============

/// A bookmark that was skipped (unsupported protocol or OAuth stub).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CyberduckSkippedRemote {
    pub name: String,
    pub kind: String,
    pub reason: String,
}

/// Result of importing Cyberduck bookmarks.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CyberduckImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<CyberduckSkippedRemote>,
    pub warnings: Vec<CyberduckImportWarning>,
    pub source_path: String,
    pub total_remotes: usize,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CyberduckImportWarning {
    pub name: String,
    pub reason: String,
}

/// A server profile to export as a `.duck` bookmark (metadata only).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CyberduckExportServer {
    /// The profile's id: the key of its secret in the passwords map
    /// ([`crate::bridge_shared::export_secret`]).
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub host: String,
    pub port: u32,
    pub username: String,
    pub protocol: Option<String>,
    pub options: Option<serde_json::Value>,
    pub provider_id: Option<String>,
    pub initial_path: Option<String>,
}

// ============ Mapping ============

struct MappedProfile {
    protocol: String,
    provider_id: Option<String>,
    host: String,
    port: u32,
    username: String,
    options: Option<serde_json::Value>,
    initial_path: Option<String>,
}

/// Outcome of mapping one `.duck` bookmark.
enum DuckOutcome {
    /// Metadata mapped: profile created (credential always None).
    Profile(MappedProfile),
    /// Bookmark recognised but not bridgeable: collect a skipped entry.
    Skip { kind: String, reason: String },
    /// Not a parseable bookmark (no Protocol/Hostname): ignore silently.
    NotABookmark,
}

/// Map a single `.duck` plist body to a profile or a skip reason.
///
/// Cyberduck `Protocol` values seen in the wild: `sftp`, `ftp`, `ftps`,
/// `s3`, `davs`, `dav`, `b2`, `azure`, `googledrive`, `onedrive`, `dropbox`.
/// Strip a redundant leading `<bucket>.` from an S3 endpoint hostname if it is a
/// virtual-host bookmark (e.g. `photos.s3.eu-central-1.amazonaws.com` with Path `/photos`).
///
/// Guards against false positives:
/// - Never strips for path-style bookmarks where the hostname is the explicit server endpoint.
/// - Never strips if the remainder has fewer than 2 dots (an apex domain like `wasabisys.com`).
/// - Never strips if the bucket is literally "s3" and the stripped host does not start with "s3."
///   (preventing accidental removal of the `s3` service label on endpoints like `s3.wasabisys.com`).
/// - Never strips if the provider endpoint is known to require an `s3.` prefix (AWS, Wasabi,
///   Filebase, Backblaze, Scaleway) and the stripped host lacks that prefix.
/// - Boundary-safe on UTF-8 hostnames.
fn strip_duplicate_bucket_prefix(endpoint_host: &str, bucket: &str, path_style: bool) -> String {
    if path_style || bucket.is_empty() {
        return endpoint_host.to_string();
    }
    let prefix = format!("{bucket}.");
    let Some(candidate) = endpoint_host.get(..prefix.len()) else {
        return endpoint_host.to_string();
    };
    if !candidate.eq_ignore_ascii_case(&prefix) {
        return endpoint_host.to_string();
    }
    let Some(stripped) = endpoint_host.get(prefix.len()..) else {
        return endpoint_host.to_string();
    };
    if stripped.split('.').count() < 3 {
        return endpoint_host.to_string();
    }
    let lower_stripped = stripped.to_ascii_lowercase();
    if bucket.eq_ignore_ascii_case("s3") && !lower_stripped.starts_with("s3.") {
        return endpoint_host.to_string();
    }
    let is_s3_prefix_provider = lower_stripped.ends_with(".amazonaws.com")
        || lower_stripped.ends_with(".wasabisys.com")
        || lower_stripped.ends_with(".filebase.io")
        || lower_stripped.ends_with(".backblazeb2.com")
        || lower_stripped.ends_with(".scw.cloud");
    if is_s3_prefix_provider
        && !(lower_stripped.starts_with("s3.") || lower_stripped.starts_with("s3-"))
    {
        return endpoint_host.to_string();
    }

    stripped.to_string()
}

fn map_duck(xml: &str) -> DuckOutcome {
    let field = |k: &str| crate::bridge_shared::plist_field(xml, k);

    // The protocol is a name from a fixed set, so it is read without the
    // spaces at its ends. Other fields keep their source spelling; a URL-shaped
    // Hostname is reduced to its safe authority below.
    let protocol_raw = match field("Protocol").map(|p| p.trim().to_lowercase()) {
        Some(p) if !p.is_empty() => p,
        _ => return DuckOutcome::NotABookmark,
    };

    let raw_hostname = field("Hostname").unwrap_or_default();
    let cleaned_hostname = if raw_hostname.contains("://")
        || raw_hostname.contains('@')
        || raw_hostname.contains('?')
        || raw_hostname.contains('#')
        || raw_hostname.contains('/')
    {
        crate::bridge_shared::try_hostname_field(&raw_hostname)
    } else {
        Some(raw_hostname.clone())
    };
    let Some((hostname, inline_port)) = cleaned_hostname
        .as_deref()
        .and_then(crate::bridge_shared::split_host_port)
    else {
        return DuckOutcome::Skip {
            kind: crate::bridge_shared::sanitize_warning_name(&protocol_raw, "unknown"),
            reason: "invalid or ambiguous Hostname".into(),
        };
    };
    let username = field("Username").unwrap_or_default();
    let region = field("Region");
    let path = field("Path").filter(|s| !s.is_empty());
    let hostname_path = crate::bridge_shared::split_endpoint(&raw_hostname)
        .map(|parts| {
            percent_encoding::percent_decode_str(parts.path)
                .decode_utf8()
                .map(|path| path.into_owned())
                .unwrap_or_else(|_| parts.path.to_string())
        })
        .filter(|path| !path.is_empty() && path != "/");
    // A separate valid Port wins; an inline port is next, then the default.
    let port_field = field("Port")
        .and_then(|p| p.trim().parse::<u32>().ok())
        .filter(|port| (1..=65535).contains(port))
        .or_else(|| inline_port.map(u32::from));

    match protocol_raw.as_str() {
        "sftp" => DuckOutcome::Profile(MappedProfile {
            protocol: "sftp".into(),
            provider_id: None,
            host: hostname,
            port: port_field.unwrap_or(22),
            username,
            options: None,
            initial_path: path,
        }),

        "ftp" => DuckOutcome::Profile(MappedProfile {
            protocol: "ftp".into(),
            provider_id: None,
            host: hostname,
            port: port_field.unwrap_or(21),
            username,
            options: None,
            initial_path: path,
        }),

        // Cyberduck's `ftps` is "FTP-SSL (Explicit AUTH TLS)": explicit on 21.
        // Without a stored mode AeroFTP opens an `ftps` profile as implicit.
        "ftps" | "ftp-ssl" => DuckOutcome::Profile(MappedProfile {
            protocol: "ftps".into(),
            provider_id: None,
            host: hostname,
            port: port_field.unwrap_or(21),
            username,
            options: Some(serde_json::json!({ "tlsMode": "explicit" })),
            initial_path: path,
        }),
        "ftpis" => DuckOutcome::Profile(MappedProfile {
            protocol: "ftps".into(),
            provider_id: None,
            host: hostname,
            port: port_field.unwrap_or(990),
            username,
            options: Some(serde_json::json!({ "tlsMode": "implicit" })),
            initial_path: path,
        }),

        // S3: provider inferred from endpoint host, falling back to region.
        "s3" => {
            let mut opts: Vec<(&str, Option<String>)> = vec![("region", region.clone())];
            // Written by Cyberduck (and by our exporter) into the bookmark's
            // `Custom` dictionary when the server answers only path-style.
            let path_style = field("s3.bucket.virtualhost.disable")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            // A Cyberduck S3 Path is bucket[/prefix]; expose the bucket too.
            // If the bookmark host already starts with `<bucket>.`, strip it
            // for virtual-host endpoints so requests do not duplicate the bucket (e.g. photos.photos.<host>).
            // Do not strip for path-style endpoints where the hostname is the full server endpoint.
            let mut endpoint_host = hostname.clone();
            if let Some(p) = path.as_deref() {
                let bucket = p.trim_start_matches('/').split('/').next().unwrap_or("");
                if !bucket.is_empty() {
                    opts.push(("bucket", Some(bucket.to_string())));
                    endpoint_host =
                        strip_duplicate_bucket_prefix(&endpoint_host, bucket, path_style);
                }
            }
            let provider_id = {
                let by_host = crate::bridge_shared::map_s3_provider_from_endpoint(&endpoint_host);
                if by_host != "custom-s3" {
                    by_host
                } else if let Some(r) = region.as_deref().filter(|s| !s.is_empty()) {
                    crate::bridge_shared::map_s3_provider(r)
                } else {
                    by_host
                }
            };
            let initial_path = path.as_deref().and_then(|path| {
                let path = path.trim_start_matches('/');
                let (_, prefix) = path.split_once('/')?;
                (!prefix.is_empty()).then(|| format!("/{prefix}"))
            });
            let mut options = crate::bridge_shared::json_map(&opts);
            if path_style {
                options.insert("pathStyle".into(), serde_json::Value::Bool(true));
            }
            DuckOutcome::Profile(MappedProfile {
                protocol: "s3".into(),
                provider_id: Some(provider_id.to_string()),
                host: endpoint_host,
                port: port_field.unwrap_or(443),
                username,
                options: if options.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(options))
                },
                initial_path,
            })
        }

        // Backblaze B2 native: route to the S3-style B2 providerId so the
        // profile lands on the same backend other bridge modules use.
        "b2" => DuckOutcome::Profile(MappedProfile {
            protocol: "s3".into(),
            provider_id: Some("backblaze-b2".into()),
            host: hostname,
            port: 443,
            username,
            options: None,
            initial_path: path,
        }),

        // davs = WebDAV over HTTPS (443), dav = WebDAV (defaults to 443,
        // 80 only if the bookmark explicitly pins it).
        "davs" => DuckOutcome::Profile(MappedProfile {
            protocol: "webdav".into(),
            provider_id: Some(crate::bridge_shared::map_webdav_vendor(&hostname).to_string()),
            host: hostname,
            port: port_field.unwrap_or(443),
            username,
            options: None,
            initial_path: path.or(hostname_path),
        }),

        "dav" => DuckOutcome::Profile(MappedProfile {
            protocol: "webdav".into(),
            provider_id: Some(crate::bridge_shared::map_webdav_vendor(&hostname).to_string()),
            host: hostname,
            port: port_field.unwrap_or(443),
            username,
            options: None,
            initial_path: path.or(hostname_path),
        }),

        // Azure needs a SAS token / account key that the bookmark never
        // carries (Credential Manager only): cannot stub a usable profile.
        "azure" => DuckOutcome::Skip {
            kind: "azure".into(),
            reason: "Azure SAS not in bookmark".into(),
        },

        // OAuth providers: provider-issued token, not bridgeable.
        "googledrive" | "google drive" | "onedrive" | "dropbox" => DuckOutcome::Skip {
            kind: protocol_raw.clone(),
            reason: "OAuth: provider-issued token, manual re-auth".into(),
        },

        other => {
            let kind = crate::bridge_shared::sanitize_warning_name(other, "unknown");
            DuckOutcome::Skip {
                reason: format!("unsupported Cyberduck protocol: {kind}"),
                kind,
            }
        }
    }
}

/// Derive a human-readable bookmark name: `Nickname` if present, else a
/// sanitized host label (never raw URL userinfo or query tokens), else the
/// protocol.
fn bookmark_name(xml: &str) -> String {
    crate::bridge_shared::plist_field(xml, "Nickname")
        .filter(|s| !s.is_empty())
        .map(|name| crate::bridge_shared::sanitize_warning_name(&name, "Cyberduck bookmark"))
        .or_else(|| {
            crate::bridge_shared::plist_field(xml, "Hostname")
                .filter(|s| !s.is_empty())
                .map(|host| crate::bridge_shared::safe_host_label(&host, "Cyberduck bookmark"))
        })
        .or_else(|| {
            crate::bridge_shared::plist_field(xml, "Protocol").map(|protocol| {
                crate::bridge_shared::sanitize_warning_name(&protocol, "Cyberduck bookmark")
            })
        })
        .unwrap_or_else(|| "Cyberduck bookmark".to_string())
}

#[cfg(test)]
fn ingest_duck(
    xml: &str,
    servers: &mut Vec<ServerProfileExport>,
    skipped: &mut Vec<CyberduckSkippedRemote>,
) {
    ingest_duck_with_warnings(xml, servers, skipped, &mut Vec::new());
}

/// Map one `.duck` body, pushing into `servers`, `skipped` or `warnings`.
fn ingest_duck_with_warnings(
    xml: &str,
    servers: &mut Vec<ServerProfileExport>,
    skipped: &mut Vec<CyberduckSkippedRemote>,
    warnings: &mut Vec<CyberduckImportWarning>,
) {
    let name = bookmark_name(xml);
    match map_duck(xml) {
        DuckOutcome::Profile(m) => {
            if matches!(m.protocol.as_str(), "ftp" | "ftps")
                && crate::bridge_shared::plist_field(xml, "FTP Connect Mode")
                    .is_some_and(|mode| mode.trim() == "active")
            {
                warnings.push(CyberduckImportWarning {
                    name: crate::bridge_shared::sanitize_warning_name(&name, "Cyberduck bookmark"),
                    reason: "Cyberduck requires active FTP for this bookmark; AeroFTP supports passive FTP only".to_string(),
                });
            }
            let id = format!(
                "cyberduck-{}-{}",
                name.to_lowercase().replace(' ', "-"),
                &crate::bridge_shared::uuid_v4()[..8]
            );
            servers.push(ServerProfileExport {
                id,
                name,
                host: m.host,
                port: m.port,
                username: m.username,
                protocol: Some(m.protocol),
                initial_path: m.initial_path,
                local_initial_path: None,
                color: None,
                last_connected: None,
                options: m.options,
                provider_id: m.provider_id,
                // Secret is in the OS keychain, never in the file.
                credential: None,
                has_stored_credential: Some(false),
                public_url_base: None,
                ..Default::default()
            });
        }
        DuckOutcome::Skip { kind, reason } => {
            skipped.push(CyberduckSkippedRemote { name, kind, reason });
        }
        DuckOutcome::NotABookmark => {}
    }
}

// ============ Default config path ============

/// Returns the default Cyberduck `Bookmarks` directory for the platform.
///
/// Cyberduck stores one `.duck` file per bookmark under a `Bookmarks`
/// folder. There is no Linux build of Cyberduck, so Linux returns `None`.
/// An explicit `CYBERDUCK_BOOKMARKS` env var overrides the per-OS default.
pub fn default_cyberduck_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CYBERDUCK_BOOKMARKS") {
        let pb = PathBuf::from(&p);
        if pb.exists() {
            return Some(pb);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home).join("Library/Application Support/Cyberduck/Bookmarks");
            if p.exists() {
                return Some(p);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let p = PathBuf::from(appdata).join("Cyberduck").join("Bookmarks");
            if p.exists() {
                return Some(p);
            }
        }
    }

    // Linux: no Cyberduck build exists.
    None
}

// ============ Import ============

/// Import Cyberduck bookmarks (metadata only).
///
/// `path` may be a single `.duck` file or a `Bookmarks` directory: in the
/// directory case every `*.duck` entry (non-recursive) is parsed. Passwords
/// are never present in the file (OS keychain): every imported profile has
/// `credential=None` and `has_stored_credential=Some(false)`. OAuth bookmarks
/// (googledrive/onedrive/dropbox) and Azure go to `skipped`.
pub fn import_cyberduck(path: &Path) -> Result<CyberduckImportResult, String> {
    let mut servers: Vec<ServerProfileExport> = Vec::new();
    let mut skipped: Vec<CyberduckSkippedRemote> = Vec::new();
    let mut warnings: Vec<CyberduckImportWarning> = Vec::new();
    let mut total_remotes = 0usize;

    if path.is_dir() {
        let entries =
            std::fs::read_dir(path).map_err(|e| format!("read Cyberduck Bookmarks dir: {e}"))?;
        let mut duck_files: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .map(|e| e.eq_ignore_ascii_case("duck"))
                    .unwrap_or(false)
            {
                duck_files.push(p);
            }
        }
        // Deterministic order so import IDs/skip order are stable.
        duck_files.sort();
        for p in duck_files {
            match std::fs::read_to_string(&p) {
                Ok(xml) => {
                    total_remotes += 1;
                    ingest_duck_with_warnings(&xml, &mut servers, &mut skipped, &mut warnings);
                }
                Err(e) => {
                    total_remotes += 1;
                    skipped.push(CyberduckSkippedRemote {
                        name: crate::bridge_shared::sanitize_warning_name(
                            &p.file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_else(|| p.display().to_string()),
                            "Cyberduck bookmark",
                        ),
                        kind: "unreadable".into(),
                        reason: format!("read .duck: {e}"),
                    });
                }
            }
        }
    } else {
        let xml = std::fs::read_to_string(path).map_err(|e| format!("read .duck: {e}"))?;
        total_remotes = 1;
        ingest_duck_with_warnings(&xml, &mut servers, &mut skipped, &mut warnings);
    }

    Ok(CyberduckImportResult {
        servers,
        skipped,
        warnings,
        source_path: path.display().to_string(),
        total_remotes,
    })
}

// ============ Export ============

/// Map an AeroFTP protocol/providerId back to a Cyberduck `Protocol` token.
fn cyberduck_protocol(proto: &str, provider_id: Option<&str>) -> Option<&'static str> {
    match proto {
        "sftp" => Some("sftp"),
        "ftp" => Some("ftp"),
        "ftps" => Some("ftps"),
        "webdav" => Some("davs"),
        "s3" => {
            if crate::bridge_shared::is_native_b2(proto, provider_id) {
                Some("b2")
            } else {
                Some("s3")
            }
        }
        // OAuth / Azure profiles cannot round-trip into a usable bookmark.
        _ => None,
    }
}

/// XML-escape a value for a plist `<string>` body.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

fn sanitize_filename(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "bookmark".to_string()
    } else {
        trimmed
    }
}

/// Export server profiles as Cyberduck `.duck` bookmarks (metadata only).
///
/// Per the bridge contract every source is bidirectional. Cyberduck keeps
/// secrets in the OS keychain, so the written bookmarks deliberately carry
/// NO password: the `passwords` map is accepted for signature symmetry with
/// the other exporters but is not written into the file (the user re-enters
/// the secret in Cyberduck's keychain prompt). One `.duck` plist is written
/// per exportable profile into `out` (created if absent); OAuth/Azure
/// profiles are skipped, and so is a profile whose server address cannot be
/// written as a bookmark, with the reason.
///
/// `Hostname` is a bare host: WebDAV and S3 addresses are resolved through
/// [`crate::bridge_shared::resolve_export_endpoint`], the same rules the
/// connection uses, so a WebDAV URL stored in `host` or `options` lands as
/// host + port + path. An S3 endpoint base path is a reported refusal because
/// the bookmark has no field for it. An S3 connection that addresses
/// buckets path-style (MinIO and most self-hosted gateways answer only that
/// way) carries Cyberduck's per-host `s3.bucket.virtualhost.disable`
/// property in the bookmark's `Custom` dictionary.
pub fn export_cyberduck(
    servers: &[CyberduckExportServer],
    passwords: &HashMap<String, String>,
    out: &Path,
) -> Result<crate::bridge_shared::BridgeExportOutcome, String> {
    // Signature symmetry with the other exporters; Cyberduck never persists
    // the secret in the file, so the map is intentionally unused.
    let _ = passwords;

    let mut outcome = crate::bridge_shared::BridgeExportOutcome::default();
    // One file per bookmark, on file systems where `Lab.duck` and `lab.duck`
    // are usually one file: the second would replace the first.
    let mut names = crate::bridge_shared::ExportEntryNames::ignoring_case(
        servers.iter().map(|s| sanitize_filename(&s.name)),
    );

    for server in servers {
        let proto = server.protocol.as_deref().unwrap_or("ftp");
        let Some(mut duck_proto) = cyberduck_protocol(proto, server.provider_id.as_deref()) else {
            continue;
        };
        // FTP: Cyberduck's `ftps` is explicit AUTH TLS and `ftp` is cleartext;
        // it has no implicit FTPS. Follow the TLS the connection uses.
        if proto == "ftp" || proto == "ftps" {
            match crate::bridge_shared::ftp_tls_mode_for_export(proto, server.options.as_ref()) {
                Some("implicit") => {
                    outcome.skip(
                        &server.name,
                        "implicit FTPS: Cyberduck only speaks explicit AUTH TLS",
                    );
                    continue;
                }
                Some("explicit") | Some("explicit_if_available") => duck_proto = "ftps",
                _ => duck_proto = "ftp",
            }
        }

        // Native B2 talks to the B2 API host written below, so the profile
        // needs no S3 endpoint.
        let endpoint = if duck_proto == "b2" {
            None
        } else {
            match crate::bridge_shared::resolve_export_endpoint(
                proto,
                &server.host,
                server.port,
                &server.username,
                server.options.as_ref(),
                server.provider_id.as_deref(),
            ) {
                Ok(e) => e,
                Err(reason) => {
                    outcome.skip(&server.name, reason);
                    continue;
                }
            }
        };

        if duck_proto == "s3"
            && endpoint
                .as_ref()
                .is_some_and(|endpoint| !endpoint.path.is_empty())
        {
            outcome.skip(
                &server.name,
                "Cyberduck's S3 bookmark cannot preserve an endpoint base path",
            );
            continue;
        }

        // (Hostname, Port, server path prefix, path-style)
        let (hostname, port, base_path, path_style) = match (duck_proto, &endpoint) {
            // Native B2 talks to the B2 API host, never to the S3 gateway.
            ("b2", _) => ("api.backblazeb2.com".to_string(), 443, String::new(), false),
            ("s3", Some(ep)) if !ep.is_tls() => {
                outcome.skip(
                    &server.name,
                    format!(
                        "cleartext S3 endpoint {}: Cyberduck's S3 protocol is HTTPS only \
                         (the \"S3 (HTTP)\" connection profile is needed)",
                        ep.base_url()
                    ),
                );
                continue;
            }
            ("s3", Some(ep)) => (
                ep.host.clone(),
                u32::from(ep.effective_port()),
                String::new(),
                ep.s3_path_style,
            ),
            ("s3", None) => ("s3.amazonaws.com".to_string(), 443, String::new(), false),
            (_, Some(ep)) => {
                if duck_proto == "davs" && !ep.is_tls() {
                    duck_proto = "dav";
                }
                (
                    ep.host.clone(),
                    u32::from(ep.effective_port()),
                    ep.path.clone(),
                    false,
                )
            }
            (_, None) => (
                server.host.trim().to_string(),
                server.port,
                String::new(),
                false,
            ),
        };

        // Cyberduck S3 Path is bucket[/prefix]. The stored start folder is
        // always bucket-relative, even when its first segment repeats the bucket.
        // WebDAV Path is the
        // server path: the URL's own path, then the profile's start folder.
        // The start folder as the profile opens it: `{username}` filled, or
        // the profile skipped with the reason (`export_start_folder`).
        let initial_path = match server
            .initial_path
            .as_deref()
            .filter(|s| !s.is_empty() && *s != "/")
            .map(|p| crate::bridge_shared::export_start_folder(p, &server.username))
            .transpose()
        {
            Ok(path) => path,
            Err(reason) => {
                outcome.skip(&server.name, reason);
                continue;
            }
        };
        let path_value = if duck_proto == "s3" || duck_proto == "b2" {
            let bucket = server
                .options
                .as_ref()
                .and_then(|v| v.get("bucket"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            match (bucket, initial_path) {
                (Some(bucket), Some(path)) => {
                    Some(format!("{bucket}/{}", path.trim_start_matches('/')))
                }
                (Some(bucket), None) => Some(bucket),
                (None, path) => path,
            }
        } else {
            match (base_path.is_empty(), initial_path) {
                (true, p) => p,
                (false, None) => Some(format!("{base_path}/")),
                (false, Some(p)) => Some(format!("{base_path}/{}", p.trim_start_matches('/'))),
            }
        };

        let stored_region = server
            .options
            .as_ref()
            .and_then(|v| v.get("region"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let region = if duck_proto == "s3" {
            crate::bridge_shared::s3_export_region(
                &server.host,
                server.options.as_ref(),
                server.provider_id.as_deref(),
            )
            .or(stored_region)
        } else {
            stored_region
        };

        let mut body = String::new();
        body.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        body.push_str(
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        );
        body.push_str("<plist version=\"1.0\">\n<dict>\n");
        body.push_str(&format!(
            "\t<key>Protocol</key>\n\t<string>{}</string>\n",
            duck_proto
        ));
        body.push_str(&format!(
            "\t<key>Nickname</key>\n\t<string>{}</string>\n",
            xml_escape(&server.name)
        ));
        body.push_str(&format!(
            "\t<key>Hostname</key>\n\t<string>{}</string>\n",
            xml_escape(&hostname)
        ));
        body.push_str(&format!("\t<key>Port</key>\n\t<string>{}</string>\n", port));
        // Same wire user as the rclone export: for Puter the account is in
        // the Hostname/Path above and the bookmark's Username is `-token`.
        let wire_user = crate::providers::types::puter_export_wire_user(
            server.provider_id.as_deref(),
            &server.username,
        );
        body.push_str(&format!(
            "\t<key>Username</key>\n\t<string>{}</string>\n",
            xml_escape(&wire_user)
        ));
        if let Some(p) = &path_value {
            body.push_str(&format!(
                "\t<key>Path</key>\n\t<string>{}</string>\n",
                xml_escape(p)
            ));
        }
        if let Some(r) = &region {
            body.push_str(&format!(
                "\t<key>Region</key>\n\t<string>{}</string>\n",
                xml_escape(r)
            ));
        }
        if path_style {
            body.push_str(
                "\t<key>Custom</key>\n\t<dict>\n\
                 \t\t<key>s3.bucket.virtualhost.disable</key>\n\
                 \t\t<string>true</string>\n\t</dict>\n",
            );
        }
        body.push_str("</dict>\n</plist>\n");

        // Stable, collision-free file name per bookmark.
        let file_name = format!("{}.duck", names.claim(&sanitize_filename(&server.name)));

        // The folder only once a bookmark goes in it: an export with
        // nothing to write leaves the destination as it was.
        std::fs::create_dir_all(out).map_err(|e| format!("create Cyberduck Bookmarks dir: {e}"))?;
        crate::bridge_shared::atomic_write_600(&out.join(&file_name), body.as_bytes())?;
        outcome.exported += 1;
    }

    Ok(outcome)
}

// ============ Tests ============

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backblaze_s3_and_native_b2_keep_their_bookmark_protocol() {
        for (kind, provider_id) in [("s3", "backblaze"), ("b2", "backblaze-b2")] {
            let xml = S3_DUCK
                .replace("<string>s3</string>", &format!("<string>{kind}</string>"))
                .replace("s3.wasabisys.com", "s3.us-west-004.backblazeb2.com");
            let mut profiles = Vec::new();
            let mut skipped = Vec::new();
            ingest_duck(&xml, &mut profiles, &mut skipped);
            assert!(skipped.is_empty());
            assert_eq!(profiles[0].provider_id.as_deref(), Some(provider_id));
            let export: CyberduckExportServer =
                serde_json::from_value(serde_json::to_value(&profiles[0]).unwrap()).unwrap();
            let output = tempfile::tempdir().unwrap();
            assert_eq!(
                export_cyberduck(&[export], &HashMap::new(), output.path())
                    .unwrap()
                    .exported,
                1
            );
            let bookmark = std::fs::read_dir(output.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let mut round_trip = Vec::new();
            ingest_duck(
                &std::fs::read_to_string(bookmark).unwrap(),
                &mut round_trip,
                &mut skipped,
            );
            assert_eq!(round_trip[0].provider_id.as_deref(), Some(provider_id));
        }
    }

    const SFTP_DUCK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Protocol</key>
	<string>sftp</string>
	<key>Nickname</key>
	<string>My NAS</string>
	<key>Hostname</key>
	<string>nas.example.com</string>
	<key>Port</key>
	<string>2222</string>
	<key>Username</key>
	<string>admin</string>
	<key>Path</key>
	<string>/volume1/data</string>
</dict>
</plist>"#;

    const S3_DUCK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>Protocol</key>
	<string>s3</string>
	<key>Nickname</key>
	<string>Wasabi Backup</string>
	<key>Hostname</key>
	<string>s3.wasabisys.com</string>
	<key>Port</key>
	<string>443</string>
	<key>Username</key>
	<string>AKIAEXAMPLE</string>
	<key>Path</key>
	<string>/my-bucket/backups</string>
	<key>Region</key>
	<string>us-east-1</string>
</dict>
</plist>"#;

    const GDRIVE_DUCK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>Protocol</key>
	<string>googledrive</string>
	<key>Nickname</key>
	<string>Personal Drive</string>
	<key>Hostname</key>
	<string>www.googleapis.com</string>
	<key>Username</key>
	<string>user@example.com</string>
</dict>
</plist>"#;

    fn write_tmp(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aeroftp-cyberduck-test-{}",
            crate::bridge_shared::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn ftp_connect_mode_active_is_warned_and_passive_is_unchanged() {
        for (mode, expected_warnings) in [("active", 1), ("passive", 0)] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp</string><key>Nickname</key><string>FTP site</string><key>Hostname</key><string>ftp.example.com</string><key>Port</key><integer>21</integer><key>Username</key><string>user</string><key>FTP Connect Mode</key><string>{mode}</string></dict></plist>"#
            );
            let path = write_tmp(mode, &xml);
            let result = import_cyberduck(&path).unwrap();
            assert_eq!(result.servers.len(), 1, "{mode}");
            assert!(result.skipped.is_empty(), "{mode}");
            assert_eq!(result.warnings.len(), expected_warnings, "{mode}");
            if mode == "active" {
                assert!(result.warnings[0].reason.contains("active FTP"));
            }
        }
    }

    #[test]
    fn sftp_inline_port_is_used_unless_a_separate_port_wins() {
        let inline = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>sftp</string><key>Hostname</key><string>sftp://nas.example.test:2222</string></dict></plist>"#;
        let DuckOutcome::Profile(mapped) = map_duck(inline) else {
            panic!("inline SFTP port must import");
        };
        assert_eq!(mapped.host, "nas.example.test");
        assert_eq!(mapped.port, 2222);

        let separate = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>sftp</string><key>Hostname</key><string>sftp://nas.example.test:2222</string><key>Port</key><integer>22</integer></dict></plist>"#;
        let DuckOutcome::Profile(mapped) = map_duck(separate) else {
            panic!("separate SFTP port must import");
        };
        assert_eq!(mapped.port, 22);

        let invalid = separate.replace("<integer>22</integer>", "<integer>65536</integer>");
        let DuckOutcome::Profile(mapped) = map_duck(&invalid) else {
            panic!("an invalid separate port must not prevent the inline import");
        };
        assert_eq!(mapped.port, 2222);
    }

    #[test]
    fn webdav_hostname_url_preserves_its_path_when_path_is_omitted() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>davs</string><key>Hostname</key><string>https://dav.example.test/team</string></dict></plist>"#;
        let DuckOutcome::Profile(mapped) = map_duck(xml) else {
            panic!("URL-shaped WebDAV hostname must import");
        };
        assert_eq!(mapped.host, "dav.example.test");
        assert_eq!(mapped.initial_path.as_deref(), Some("/team"));
        let config = crate::providers::WebDavConfig::from_provider_config(
            &crate::providers::ProviderConfig {
                name: "dav".to_string(),
                provider_type: crate::providers::ProviderType::WebDav,
                host: mapped.host.clone(),
                port: Some(mapped.port as u16),
                username: None,
                password: None,
                initial_path: mapped.initial_path.clone(),
                extra: HashMap::new(),
            },
        )
        .unwrap();
        assert_eq!(config.url, "https://dav.example.test");
        assert_eq!(config.initial_path.as_deref(), Some("/team"));

        let separate = xml.replace("</dict>", "<key>Path</key><string>/other</string></dict>");
        let DuckOutcome::Profile(mapped) = map_duck(&separate) else {
            panic!("separate Path must import");
        };
        assert_eq!(mapped.initial_path.as_deref(), Some("/other"));
    }

    #[test]
    fn webdav_hostname_url_percent_decodes_the_start_folder_once() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>davs</string><key>Hostname</key><string>https://dav.example.test/team%20docs</string></dict></plist>"#;
        let DuckOutcome::Profile(mapped) = map_duck(xml) else {
            panic!("percent-encoded WebDAV hostname must import");
        };
        assert_eq!(mapped.initial_path.as_deref(), Some("/team docs"));
        let config = crate::providers::ProviderConfig {
            name: "dav".to_string(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: mapped.host,
            port: Some(mapped.port as u16),
            username: None,
            password: None,
            initial_path: mapped.initial_path,
            extra: HashMap::new(),
        };
        assert_eq!(
            crate::providers::WebDavProvider::start_folder_request_url(&config),
            "https://dav.example.test/team%20docs"
        );
    }

    #[test]
    fn azure_connection_string_nickname_is_redacted_in_profile_and_warning() {
        let secret = "SYNTHETIC_AZURE_ACCOUNT_KEY";
        let nickname = format!("DefaultEndpointsProtocol=https;AccountName=lab;AccountKey={secret};EndpointSuffix=core.windows.net");
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp</string><key>Nickname</key><string>{nickname}</string><key>Hostname</key><string>ftp.example.test</string><key>FTP Connect Mode</key><string>active</string></dict></plist>"#
        );
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        let mut warnings = Vec::new();
        ingest_duck_with_warnings(&xml, &mut servers, &mut skipped, &mut warnings);

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "Cyberduck bookmark");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].name, "Cyberduck bookmark");
        let serialized = serde_json::to_string(&(&servers, &skipped, &warnings)).unwrap();
        assert!(!serialized.contains(secret), "{serialized}");
        assert!(!serialized.contains("AccountKey"), "{serialized}");
    }

    #[test]
    fn invalid_host_skip_sanitizes_credential_bearing_protocol() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp://alice:pw@host?token=x</string><key>Hostname</key><string>ftp://alice:pa/ss@host</string></dict></plist>"#;
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(xml, &mut servers, &mut skipped);

        assert!(servers.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].kind, "host");
        let serialized = serde_json::to_string(&skipped).unwrap();
        for secret in ["alice", "pw", "token=x", "pa/ss"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn protocol_fallback_skip_name_is_sanitized() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp://alice:pw@host?token=x</string></dict></plist>"#;
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(xml, &mut servers, &mut skipped);

        assert!(servers.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "host");
        assert_eq!(skipped[0].kind, "host");
        let serialized = serde_json::to_string(&skipped).unwrap();
        for secret in ["alice", "pw", "token=x"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn unnamed_active_ftp_bookmark_warning_strips_url_credentials_from_hostname() {
        let user = "duckuser";
        let pw = "duckTopSecretPw";
        let tok = "duckTokSecret";
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp</string><key>Hostname</key><string>ftp://{user}:{pw}@ftp.example.com?token={tok}</string><key>Port</key><integer>21</integer><key>Username</key><string>user</string><key>FTP Connect Mode</key><string>active</string></dict></plist>"#
        );
        let path = write_tmp("unnamed-secret.duck", &xml);
        let result = import_cyberduck(&path).unwrap();
        assert_eq!(result.servers.len(), 1);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.warnings[0].name, "ftp.example.com");
        assert!(result.warnings[0].reason.contains("active FTP"));
        assert_eq!(result.servers[0].name, "ftp.example.com");
        assert_eq!(result.servers[0].host, "ftp.example.com");
        let serialized =
            serde_json::to_string(&(&result.servers, &result.skipped, &result.warnings)).unwrap();
        for secret in [user, pw, tok] {
            assert!(
                !serialized.contains(secret),
                "{secret} leaked into warning: {serialized}"
            );
        }

        // Ambiguous Hostname is skipped with a generic bookmark label.
        let amb_pw = "pa/ssSecret";
        let amb_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp</string><key>Hostname</key><string>ftp://{user}:{amb_pw}@ftp.example.com</string><key>Port</key><integer>21</integer><key>Username</key><string>user</string><key>FTP Connect Mode</key><string>active</string></dict></plist>"#
        );
        let amb_path = write_tmp("unnamed-amb.duck", &amb_xml);
        let amb_result = import_cyberduck(&amb_path).unwrap();
        assert!(amb_result.servers.is_empty());
        assert!(amb_result.warnings.is_empty());
        assert_eq!(amb_result.skipped.len(), 1);
        assert_eq!(amb_result.skipped[0].name, "Cyberduck bookmark");
        let amb_json = serde_json::to_string(&amb_result.skipped).unwrap();
        for secret in [user, "pa/ss", "ssSecret"] {
            assert!(
                !amb_json.contains(secret),
                "{secret} leaked into warning: {amb_json}"
            );
        }

        // URL-shaped Nickname with credentials and query token is also redacted in warnings.
        let nick_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Protocol</key><string>ftp</string><key>Nickname</key><string>ftp://{user}:{pw}@ftp.example.com?token={tok}</string><key>Hostname</key><string>ftp.example.com</string><key>Port</key><integer>21</integer><key>Username</key><string>user</string><key>FTP Connect Mode</key><string>active</string></dict></plist>"#
        );
        let nick_path = write_tmp("named-url-secret.duck", &nick_xml);
        let nick_result = import_cyberduck(&nick_path).unwrap();
        assert_eq!(nick_result.warnings.len(), 1);
        assert_eq!(nick_result.warnings[0].name, "ftp.example.com");
        assert_eq!(nick_result.servers[0].name, "ftp.example.com");
        let nick_json = serde_json::to_string(&(
            &nick_result.servers,
            &nick_result.skipped,
            &nick_result.warnings,
        ))
        .unwrap();
        for secret in [user, pw, tok] {
            assert!(
                !nick_json.contains(secret),
                "{secret} leaked from Nickname into warning: {nick_json}"
            );
        }
    }

    #[test]
    fn test_parse_sftp_bookmark() {
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(SFTP_DUCK, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        assert!(skipped.is_empty());
        let s = &servers[0];
        assert_eq!(s.name, "My NAS");
        assert_eq!(s.protocol.as_deref(), Some("sftp"));
        assert_eq!(s.host, "nas.example.com");
        assert_eq!(s.port, 2222);
        assert_eq!(s.username, "admin");
        assert_eq!(s.initial_path.as_deref(), Some("/volume1/data"));
        // Secret policy: keychain, never in the file.
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
    }

    #[test]
    fn test_parse_s3_bookmark_with_region() {
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(S3_DUCK, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        let s = &servers[0];
        assert_eq!(s.protocol.as_deref(), Some("s3"));
        // Provider inferred from the wasabisys.com endpoint host.
        assert_eq!(s.provider_id.as_deref(), Some("wasabi"));
        let opts = s.options.as_ref().expect("S3 options").as_object().unwrap();
        assert_eq!(
            opts.get("region").and_then(|v| v.as_str()),
            Some("us-east-1")
        );
        assert_eq!(
            opts.get("bucket").and_then(|v| v.as_str()),
            Some("my-bucket")
        );
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
    }

    #[test]
    fn test_s3_bookmark_without_region_keeps_its_host_endpoint() {
        // A Cyberduck IBM COS bookmark stores the endpoint only in Hostname and
        // often no Region. The importer now names the `ibm-cos` preset, whose
        // template must not replace that host on the CLI/MCP connect path.
        let xml = S3_DUCK
            .replace(
                "s3.wasabisys.com",
                "s3.us-south.cloud-object-storage.appdomain.cloud",
            )
            .replace("\t<key>Region</key>\n\t<string>us-east-1</string>\n", "");
        assert!(!xml.contains("Region"));
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(&xml, &mut servers, &mut skipped);
        let s = &servers[0];
        assert_eq!(s.provider_id.as_deref(), Some("ibm-cos"));
        let profile = serde_json::json!({ "providerId": s.provider_id, "options": s.options });
        let mut extra = std::collections::HashMap::new();
        crate::profile_loader::apply_profile_options(&mut extra, &profile);
        let endpoint = crate::profile_loader::apply_s3_profile_defaults(
            &mut extra,
            s.provider_id.as_deref(),
            &s.host,
        );
        assert_eq!(
            endpoint.as_deref(),
            Some("s3.us-south.cloud-object-storage.appdomain.cloud")
        );
        assert!(!extra.contains_key("endpoint"));
    }

    #[test]
    fn test_s3_bookmark_strips_duplicate_bucket_from_virtual_host_endpoint() {
        // A Cyberduck bookmark whose hostname already carries the bucket
        // (e.g. `my-bucket.s3.wasabisys.com` with Path `/my-bucket/subfolder`)
        // must strip the redundant leading bucket prefix so virtual-host
        // requests target `my-bucket.s3.wasabisys.com` instead of duplicating
        // the bucket (`my-bucket.my-bucket.s3.wasabisys.com`).
        let xml = S3_DUCK
            .replace("s3.wasabisys.com", "my-bucket.s3.wasabisys.com")
            .replace("/my-bucket/backups", "/my-bucket/subfolder");
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(&xml, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        let s = &servers[0];
        assert_eq!(s.protocol.as_deref(), Some("s3"));
        assert_eq!(s.host, "s3.wasabisys.com");
        assert_eq!(s.provider_id.as_deref(), Some("wasabi"));
        let opts = s.options.as_ref().expect("S3 options").as_object().unwrap();
        assert_eq!(
            opts.get("bucket").and_then(|v| v.as_str()),
            Some("my-bucket")
        );
        assert_eq!(s.initial_path.as_deref(), Some("/subfolder"));

        // Case-insensitive hostname matching check.
        let xml_case = S3_DUCK
            .replace("s3.wasabisys.com", "MY-BUCKET.s3.wasabisys.com")
            .replace("/my-bucket/backups", "/my-bucket/subfolder");
        let mut servers_case = Vec::new();
        let mut skipped_case = Vec::new();
        ingest_duck(&xml_case, &mut servers_case, &mut skipped_case);
        assert_eq!(servers_case.len(), 1);
        assert_eq!(servers_case[0].host, "s3.wasabisys.com");
    }

    #[test]
    fn test_s3_bookmark_path_style_preserves_hostname_matching_bucket() {
        // When path-style is forced (s3.bucket.virtualhost.disable = true),
        // the hostname is the exact endpoint (e.g. backup.example.com with Path /backup/files).
        // Virtual-host addressing is disabled, so the leading label must NOT be stripped.
        const PATH_STYLE_DUCK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>Protocol</key>
	<string>s3</string>
	<key>Nickname</key>
	<string>Custom S3 Path Style</string>
	<key>Hostname</key>
	<string>backup.example.com</string>
	<key>Port</key>
	<string>443</string>
	<key>Username</key>
	<string>AKIAEXAMPLE</string>
	<key>Path</key>
	<string>/backup/files</string>
	<key>Custom</key>
	<dict>
		<key>s3.bucket.virtualhost.disable</key>
		<string>true</string>
	</dict>
</dict>
</plist>"#;

        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(PATH_STYLE_DUCK, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        let s = &servers[0];
        assert_eq!(s.host, "backup.example.com");
        let opts = s.options.as_ref().expect("S3 options").as_object().unwrap();
        assert_eq!(opts.get("bucket").and_then(|v| v.as_str()), Some("backup"));
        assert_eq!(opts.get("pathStyle").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(s.initial_path.as_deref(), Some("/files"));
    }

    #[test]
    fn test_s3_bookmark_non_ascii_hostname_does_not_panic() {
        // Non-ASCII hostnames (e.g. IDN or raw Unicode) must not cause string-slicing panics
        // when checked against a bucket prefix whose byte length falls mid-character.
        let xml = S3_DUCK
            .replace("s3.wasabisys.com", "aé.example.com")
            .replace("/my-bucket/backups", "/a");
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(&xml, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].host, "aé.example.com");
    }

    #[test]
    fn test_s3_bookmark_service_label_matching_bucket_is_not_stripped() {
        // A bookmark pointing directly to the service endpoint (e.g. Hostname=s3.wasabisys.com)
        // with a bucket that matches the service label (e.g. Path=/s3/files) must NOT have
        // the service label stripped, which would otherwise corrupt the host into `wasabisys.com`.
        let xml = S3_DUCK.replace("/my-bucket/backups", "/s3/files");
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(&xml, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].host, "s3.wasabisys.com");
        let opts = servers[0]
            .options
            .as_ref()
            .expect("S3 options")
            .as_object()
            .unwrap();
        assert_eq!(opts.get("bucket").and_then(|v| v.as_str()), Some("s3"));
    }

    #[test]
    fn test_s3_bookmark_strips_bucket_starting_with_s3_prefix_on_third_party_provider() {
        // A virtual-host bookmark with a bucket named `s3-backups` on Tigris (`t3.storage.dev`)
        // must strip the `s3-backups.` prefix down to `t3.storage.dev`, recognizing Tigris
        // rather than failing to strip because of the `s3-` prefix.
        let xml = S3_DUCK
            .replace("s3.wasabisys.com", "s3-backups.t3.storage.dev")
            .replace("/my-bucket/backups", "/s3-backups/files");
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(&xml, &mut servers, &mut skipped);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].host, "t3.storage.dev");
        assert_eq!(servers[0].provider_id.as_deref(), Some("tigris"));
        let opts = servers[0]
            .options
            .as_ref()
            .expect("S3 options")
            .as_object()
            .unwrap();
        assert_eq!(
            opts.get("bucket").and_then(|v| v.as_str()),
            Some("s3-backups")
        );
    }

    #[test]
    fn test_googledrive_is_skipped_oauth() {
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        ingest_duck(GDRIVE_DUCK, &mut servers, &mut skipped);
        assert!(servers.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].kind, "googledrive");
        assert_eq!(
            skipped[0].reason,
            "OAuth: provider-issued token, manual re-auth"
        );
    }

    #[test]
    fn test_import_directory_of_bookmarks() {
        let dir = std::env::temp_dir().join(format!(
            "aeroftp-cyberduck-dir-{}",
            crate::bridge_shared::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nas.duck"), SFTP_DUCK).unwrap();
        std::fs::write(dir.join("wasabi.duck"), S3_DUCK).unwrap();
        std::fs::write(dir.join("drive.duck"), GDRIVE_DUCK).unwrap();
        // A non-.duck file must be ignored entirely.
        std::fs::write(dir.join("README.txt"), "ignore me").unwrap();

        let result = import_cyberduck(&dir).expect("should import dir");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(result.total_remotes, 3);
        assert_eq!(result.servers.len(), 2); // sftp + s3
        assert_eq!(result.skipped.len(), 1); // gdrive OAuth
        assert_eq!(
            result.skipped[0].reason,
            "OAuth: provider-issued token, manual re-auth"
        );
    }

    #[test]
    fn test_secret_policy_metadata_only() {
        // File-plain -> would be Some elsewhere; Cyberduck keychain -> None.
        let p = write_tmp("nas.duck", SFTP_DUCK);
        let result = import_cyberduck(&p).expect("import single file");
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
        assert_eq!(result.servers.len(), 1);
        let s = &result.servers[0];
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
        // Note constant is the documented expectation surface.
        assert!(CYBERDUCK_SECRET_NOTE.contains("keychain"));
    }

    #[test]
    fn test_roundtrip_metadata_only_idempotence() {
        // import -> export -> import; for a keychain source idempotence is
        // metadata-only (no credential ever travels).
        let p = write_tmp("nas.duck", SFTP_DUCK);
        let first = import_cyberduck(&p).expect("first import");
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
        assert_eq!(first.servers.len(), 1);

        let export_servers: Vec<CyberduckExportServer> = first
            .servers
            .iter()
            .map(|s| CyberduckExportServer {
                id: s.id.clone(),
                name: s.name.clone(),
                host: s.host.clone(),
                port: s.port,
                username: s.username.clone(),
                protocol: s.protocol.clone(),
                options: s.options.clone(),
                provider_id: s.provider_id.clone(),
                initial_path: s.initial_path.clone(),
            })
            .collect();

        let out_dir = std::env::temp_dir().join(format!(
            "aeroftp-cyberduck-rt-{}",
            crate::bridge_shared::uuid_v4()
        ));
        let passwords = HashMap::new();
        let written = export_cyberduck(&export_servers, &passwords, &out_dir).expect("export");
        assert_eq!(written.exported, 1);
        assert!(written.skipped.is_empty());

        let second = import_cyberduck(&out_dir).expect("re-import");
        std::fs::remove_dir_all(&out_dir).ok();

        assert_eq!(second.servers.len(), 1);
        let a = &first.servers[0];
        let b = &second.servers[0];
        assert_eq!(a.host, b.host);
        assert_eq!(a.port, b.port);
        assert_eq!(a.protocol, b.protocol);
        assert_eq!(a.username, b.username);
        assert_eq!(a.initial_path, b.initial_path);
        // Metadata-only idempotence: credential stays None on both sides.
        assert!(a.credential.is_none());
        assert!(b.credential.is_none());
        assert_eq!(b.has_stored_credential, Some(false));
    }

    #[test]
    fn test_default_path_env_override() {
        // Process-wide env: serialised with every other test that edits it.
        let _env = crate::test_env::lock();
        // On every OS the CYBERDUCK_BOOKMARKS override wins when it exists.
        let dir = std::env::temp_dir().join(format!(
            "aeroftp-cyberduck-envpath-{}",
            crate::bridge_shared::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let prev = std::env::var("CYBERDUCK_BOOKMARKS").ok();
        std::env::set_var("CYBERDUCK_BOOKMARKS", &dir);
        let resolved = default_cyberduck_config_path();
        assert_eq!(resolved.as_deref(), Some(dir.as_path()));

        // Non-existent override falls through (to per-OS default or None).
        std::env::set_var("CYBERDUCK_BOOKMARKS", dir.join("does-not-exist"));
        let missing = default_cyberduck_config_path();
        assert_ne!(missing.as_deref(), Some(dir.as_path()));

        match prev {
            Some(v) => std::env::set_var("CYBERDUCK_BOOKMARKS", v),
            None => std::env::remove_var("CYBERDUCK_BOOKMARKS"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_linux_has_no_default_path() {
        // Process-wide env: serialised with every other test that edits it.
        let _env = crate::test_env::lock();
        // No Cyberduck build on Linux: without an env override, None.
        let prev = std::env::var("CYBERDUCK_BOOKMARKS").ok();
        std::env::remove_var("CYBERDUCK_BOOKMARKS");
        assert!(default_cyberduck_config_path().is_none());
        if let Some(v) = prev {
            std::env::set_var("CYBERDUCK_BOOKMARKS", v);
        }
    }

    /// "Lab" and "lab" are one file name on the file systems macOS and
    /// Windows use, so the second bookmark replaced the first there.
    #[test]
    fn names_one_file_system_takes_for_one_file_stay_two_bookmarks() {
        let servers: Vec<CyberduckExportServer> = [("id-a", "Lab", "a"), ("id-b", "lab", "b")]
            .into_iter()
            .map(|(id, name, host)| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "name": name, "host": format!("{host}.example.com"),
                    "port": 22, "username": "u", "protocol": "sftp"
                }))
                .unwrap()
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let outcome = export_cyberduck(&servers, &HashMap::new(), dir.path()).unwrap();
        assert_eq!(outcome.exported, 2, "{:?}", outcome.skipped);
        let mut files: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, ["Lab.duck", "lab-2.duck"]);
        let second = std::fs::read_to_string(dir.path().join("lab-2.duck")).unwrap();
        assert!(
            second.contains("<string>b.example.com</string>"),
            "{second}"
        );
    }

    #[test]
    fn lifetimecloud_cyberduck_export_resolves_username_for_omitted_blank_and_string_fields() {
        let servers: Vec<CyberduckExportServer> = vec![
            serde_json::from_value(serde_json::json!({
                "id": "lc-omitted",
                "name": "lc-omitted",
                "port": 443,
                "username": "alice",
                "protocol": "webdav",
                "providerId": "lifetimecloud"
            }))
            .expect("omitted host deserializes"),
            serde_json::from_value(serde_json::json!({
                "id": "lc-blank",
                "name": "lc-blank",
                "host": "   ",
                "port": 443,
                "username": "alice",
                "protocol": "webdav",
                "providerId": "lifetimecloud",
                "initialPath": ""
            }))
            .expect("blank host deserializes"),
            serde_json::from_value(serde_json::json!({
                "id": "lc-template",
                "name": "lc-template",
                "host": "https://lifetimecloud.me/dav/{username}/",
                "port": 443,
                "username": "alice",
                "protocol": "webdav",
                "providerId": "lifetimecloud",
                "initialPath": "/"
            }))
            .expect("template host deserializes"),
            serde_json::from_value(serde_json::json!({
                "id": "lc-expanded",
                "name": "lc-expanded",
                "host": "https://lifetimecloud.me/dav/alice/",
                "port": 443,
                "username": "alice",
                "protocol": "webdav",
                "providerId": "lifetimecloud"
            }))
            .expect("expanded host deserializes"),
        ];

        let dir = tempfile::tempdir().unwrap();
        let outcome = export_cyberduck(&servers, &HashMap::new(), dir.path()).unwrap();
        assert_eq!(outcome.exported, 4, "{:?}", outcome.skipped);
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);

        for name in ["lc-omitted", "lc-blank", "lc-template", "lc-expanded"] {
            let duck = std::fs::read_to_string(dir.path().join(format!("{name}.duck"))).unwrap();
            assert!(!duck.contains("{username}"), "{name}:\n{duck}");
            assert!(
                duck.contains("<key>Protocol</key>\n\t<string>davs</string>"),
                "{name}:\n{duck}"
            );
            assert!(
                duck.contains("<key>Hostname</key>\n\t<string>lifetimecloud.me</string>"),
                "{name}:\n{duck}"
            );
            assert!(
                duck.contains("<key>Port</key>\n\t<string>443</string>"),
                "{name}:\n{duck}"
            );
            assert!(
                duck.contains("<key>Username</key>\n\t<string>alice</string>"),
                "{name}:\n{duck}"
            );
            assert!(
                duck.contains("<key>Path</key>\n\t<string>/dav/alice/</string>"),
                "{name}:\n{duck}"
            );
        }
    }

    /// The bookmark's Path is the start folder as the profile opens it, for
    /// every protocol: `{username}` filled, or the profile skipped with the
    /// reason when the user name cannot fill it (`export_start_folder`).
    /// Cyberduck's plist keeps a value's edge spaces, so a user name with one
    /// is exported and read back as it is.
    #[test]
    fn a_bookmark_path_is_the_start_folder_the_profile_opens() {
        let server = |name: &str, protocol: &str, user: &str| -> CyberduckExportServer {
            serde_json::from_value(serde_json::json!({
                "id": name, "name": name, "host": "nas.example.test", "port": 22,
                "username": user, "protocol": protocol,
                "initialPath": "/home/{username}/backup"
            }))
            .unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let servers = [
            server("nas", "sftp", "alice"),
            server("pub", "ftp", "alice"),
            server("edge", "sftp", "alice "),
            server("none", "sftp", ""),
        ];
        let outcome = export_cyberduck(&servers, &HashMap::new(), dir.path()).unwrap();
        assert_eq!(outcome.exported, 3, "{:?}", outcome.skipped);
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        assert_eq!(outcome.skipped[0].name, "none");
        assert_eq!(
            outcome.skipped[0].reason,
            crate::connection_manifest::USERNAME_TEMPLATE_MISSING
        );
        for (name, path) in [
            ("nas", "/home/alice/backup"),
            ("pub", "/home/alice/backup"),
            ("edge", "/home/alice /backup"),
        ] {
            let duck = std::fs::read_to_string(dir.path().join(format!("{name}.duck"))).unwrap();
            assert!(!duck.contains("{username}"), "{name}:\n{duck}");
            assert!(
                duck.contains(&format!("<key>Path</key>\n\t<string>{path}</string>")),
                "{name}:\n{duck}"
            );
        }
        let back = import_cyberduck(dir.path()).unwrap();
        let edge = back.servers.iter().find(|s| s.name == "edge").unwrap();
        assert_eq!(edge.username, "alice ");
        assert_eq!(edge.initial_path.as_deref(), Some("/home/alice /backup"));
    }

    #[test]
    fn export_refuses_an_s3_endpoint_base_path() {
        let server: CyberduckExportServer = serde_json::from_value(serde_json::json!({
            "id": "path",
            "name": "path",
            "host": "",
            "port": 443,
            "username": "DEMOKEY",
            "protocol": "s3",
            "providerId": "custom-s3",
            "options": {"endpoint": "https://objects.example.test:9000/gateway"},
            "initialPath": null
        }))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bookmarks");

        let outcome = export_cyberduck(&[server], &HashMap::new(), &out).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (0, 1));
        assert!(outcome.skipped[0].reason.contains("base path"));
        assert!(!out.exists());
    }

    #[test]
    fn export_joins_an_s3_bucket_and_start_folder_without_duplicating_the_bucket() {
        let server = |name: &str, path: &str| -> CyberduckExportServer {
            serde_json::from_value(serde_json::json!({
                "id": name,
                "name": name,
                "host": "s3.amazonaws.com",
                "port": 443,
                "username": "DEMOKEY",
                "protocol": "s3",
                "providerId": "amazon-s3",
                "options": {"bucket": "media"},
                "initialPath": path
            }))
            .unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let servers = [
            server("plain", "/archive"),
            server("scoped", "/photos"),
            server("bucket-named", "/media/photos"),
        ];

        let outcome = export_cyberduck(&servers, &HashMap::new(), dir.path()).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (3, 0));
        for (name, path) in [
            ("plain", "media/archive"),
            ("scoped", "media/photos"),
            ("bucket-named", "media/media/photos"),
        ] {
            let duck = std::fs::read_to_string(dir.path().join(format!("{name}.duck"))).unwrap();
            assert!(
                duck.contains(&format!("<key>Path</key>\n\t<string>{path}</string>")),
                "{name}:\n{duck}"
            );
        }

        let back = import_cyberduck(dir.path()).unwrap();
        for (name, prefix) in [
            ("plain", "/archive"),
            ("scoped", "/photos"),
            ("bucket-named", "/media/photos"),
        ] {
            let server = back.servers.iter().find(|s| s.name == name).unwrap();
            assert_eq!(server.initial_path.as_deref(), Some(prefix));
            let config = crate::providers::types::S3Config::from_provider_config(
                &crate::providers::types::ProviderConfig {
                    name: server.name.clone(),
                    provider_type: crate::providers::types::ProviderType::S3,
                    host: server.host.clone(),
                    port: Some(server.port as u16),
                    username: Some(server.username.clone()),
                    password: None,
                    initial_path: server.initial_path.clone(),
                    extra: HashMap::from([(
                        "bucket".to_string(),
                        server
                            .options
                            .as_ref()
                            .and_then(|options| options.get("bucket"))
                            .and_then(serde_json::Value::as_str)
                            .expect("reimported bucket")
                            .to_string(),
                    )]),
                },
            )
            .unwrap();
            assert_eq!(config.prefix.as_deref(), Some(prefix));
        }
    }

    /// A hand-edited bookmark is read as written, as a profile typed in the
    /// form is saved: a Hostname with an edge space keeps it (the connect then
    /// dials it as written, and the rclone export refuses it by its host),
    /// while the Protocol, a name from a fixed set, is read without spaces.
    #[test]
    fn a_hand_edited_bookmark_is_read_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let duck = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
            \t<key>Protocol</key>\n\t<string> sftp </string>\n\
            \t<key>Nickname</key>\n\t<string>edited</string>\n\
            \t<key>Hostname</key>\n\t<string> nas.example.test</string>\n\
            \t<key>Port</key>\n\t<string> 2222 </string>\n\
            \t<key>Username</key>\n\t<string>alice </string>\n\
            </dict>\n</plist>\n";
        std::fs::write(dir.path().join("edited.duck"), duck).unwrap();
        let back = import_cyberduck(dir.path()).unwrap();
        assert_eq!(back.servers.len(), 1, "{} skipped", back.skipped.len());
        let server = &back.servers[0];
        assert_eq!(server.protocol.as_deref(), Some("sftp"));
        assert_eq!(server.host, " nas.example.test");
        assert_eq!(server.username, "alice ");
        assert_eq!(server.port, 2222);
    }

    #[test]
    fn wasabi_export_writes_the_endpoint_region_and_keeps_custom_host_region() {
        for (stored, endpoint, expected_region) in [
            (
                "us-east-1",
                "https://s3.eu-central-1.wasabisys.com",
                "eu-central-1",
            ),
            (
                "us-west-1",
                "https://s3.custom-proxy.example.test",
                "us-west-1",
            ),
        ] {
            let server: CyberduckExportServer = serde_json::from_value(serde_json::json!({
                "id": "w", "name": "wasabi", "host": "", "port": 443,
                "username": "AKW", "protocol": "s3", "providerId": "wasabi",
                "options": { "bucket": "b", "region": stored, "endpoint": endpoint }
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let outcome = export_cyberduck(&[server], &HashMap::new(), dir.path()).unwrap();
            assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
            let xml = std::fs::read_to_string(dir.path().join("wasabi.duck")).unwrap();
            assert_eq!(xml.matches("<key>Region</key>").count(), 1, "{xml}");
            assert!(
                xml.contains(&format!(
                    "<key>Region</key>\n\t<string>{expected_region}</string>\n"
                )),
                "{xml}"
            );
            let host = endpoint.trim_start_matches("https://");
            assert!(xml.contains(&format!("<string>{host}</string>\n")), "{xml}");
            if expected_region != stored {
                assert!(!xml.contains(stored), "{xml}");
            }
        }
    }
}
