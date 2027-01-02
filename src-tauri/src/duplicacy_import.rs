// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Bridge: import/export Duplicacy backup-repo storage as AeroFTP profiles.
//!
//! Conceptually a Duplicacy `<repo>/.duplicacy/preferences` file is NOT a
//! transfer endpoint, it is an encrypted backup repository. The bridge value
//! is backend reuse (Fase 3 policy v1): extract the repo's storage backend
//! (B2 / S3 / SFTP / WebDAV) and materialise a normal `ServerProfileExport`
//! so AeroVault / AeroSync can point at the same storage the user already
//! backs up to. Repo-awareness is recorded only as `options.repo_kind` /
//! `options.repo_id`, no extra logic.
//!
//! Duplicacy is per-repository: the preferences file lives at
//! `<working-dir>/.duplicacy/preferences`. There is NO global config path,
//! so `default_duplicacy_config_path()` returns `None` unless the
//! `DUPLICACY_REPOSITORY` env var points at a working dir (in which case we
//! join `.duplicacy/preferences`). The caller MUST be prepared to pass the
//! repository's preferences path explicitly.
//!
//! Secret policy (per APPENDIX-BRIDGE contract):
//! | source                                   | credential | skipped/log reason                 |
//! |------------------------------------------|------------|------------------------------------|
//! | plaintext in `keys` map                  | populated  | (none)                             |
//! | env var `DUPLICACY_<NAME>_<KEY>`         | populated  | (none, resolved at import)         |
//! | absent in keys and env                   | None       | "secret in env at runtime"         |
//! | OAuth backend (gcd/one/dropbox)          | None       | "OAuth: provider-issued token, ... |
//!
//! `keys` values in `.duplicacy/preferences` are stored in plaintext (NOT
//! real encryption). On import they are re-encrypted into the AES-256-GCM
//! vault, upgrading at-rest protection. The reverse path (`export_duplicacy`)
//! re-emits them in Duplicacy's native plaintext `keys` form by design, and
//! the file is written `0600` via `atomic_write_600`.

use crate::profile_export::ServerProfileExport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ============ Source model ============

/// One entry of the `.duplicacy/preferences` JSON array.
///
/// Only the fields the bridge needs are deserialized; `#[serde(default)]` on
/// `keys` and serde's tolerance of unknown fields means extra keys
/// (`repository`, `id`, `encrypted`, `nobackup_file`, filters, ...) are
/// silently ignored.
#[derive(serde::Deserialize)]
struct DupStorage {
    #[serde(default = "default_storage_name")]
    name: String,
    storage: String,
    // Real Duplicacy writes `"keys": null` (not just an absent field)
    // whenever no credential is saved in the preferences, e.g. local-backend
    // repos or `-no-save-password`. `#[serde(default)]` alone only covers an
    // ABSENT field, so an explicit `null` made serde fail with
    // "invalid type: null, expected a map" and the whole import aborted.
    // Treat both absent and null as an empty map.
    #[serde(default, deserialize_with = "de_null_or_map")]
    keys: HashMap<String, String>,
}

fn default_storage_name() -> String {
    "default".to_string()
}

/// `(username, credential, extra_options)` resolved per storage backend.
type BackendSecret = (String, Option<String>, Vec<(&'static str, Option<String>)>);

/// Deserialize `keys`, mapping JSON `null` (Duplicacy's own output when no
/// secret is stored) to an empty map instead of erroring.
fn de_null_or_map<'de, D>(de: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(Option::<HashMap<String, String>>::deserialize(de)?.unwrap_or_default())
}

/// A Duplicacy `storage` URL taken apart.
struct ParsedStorage {
    protocol: &'static str,
    provider_id: Option<String>,
    /// Bare `host[:port]` for SFTP and S3 (whose scheme travels in the
    /// `endpoint` option); the whole URL for WebDAV, which reads it from `host`.
    host: String,
    /// Only when the URL carries one.
    port: Option<u32>,
    /// The `user@` of the URL, when present.
    username: Option<String>,
    initial_path: Option<String>,
    options: Vec<(&'static str, Option<String>)>,
    /// S3 only: the `minio://` / `minios://` forms address buckets path-style.
    path_style: bool,
}

/// `[user@]host[:port]` -> (user, host, port).
fn split_authority(a: &str) -> (Option<String>, String, Option<u32>) {
    let (user, hostport) = match a.rsplit_once('@') {
        Some((u, h)) => (Some(u.to_string()).filter(|u| !u.is_empty()), h),
        None => (None, a),
    };
    match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => match p.parse::<u32>() {
            Ok(port) => (user, h.to_string(), Some(port)),
            Err(_) => (user, hostport.to_string(), None),
        },
        _ => (user, hostport.to_string(), None),
    }
}

/// Parse a Duplicacy `storage` URL. Returns `None` for OAuth-only schemes
/// (`gcd`/`one`/`dropbox`) so the caller can emit an OAuth skipped reason,
/// and for any unknown scheme.
///
/// Forms (Duplicacy's own): `b2://bucket`, `s3://[region@]host/bucket/path`
/// and `s3c://` (HTTPS, virtual-host), `minio://` (HTTP) and `minios://`
/// (HTTPS) with path-style buckets, `wasabi://[region@]host/bucket/path`,
/// `sftp://user@host[:port]/relative` or `//absolute`, `webdav://` (HTTPS) and
/// `webdav-http://user@host[:port]/path`.
fn parse_storage_url(u: &str) -> Option<ParsedStorage> {
    let (scheme, rest) = u.split_once("://")?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    match scheme {
        // b2://bucket -> backblaze-b2, bucket lands in initial_path
        "b2" => Some(ParsedStorage {
            protocol: "s3",
            provider_id: Some("backblaze-b2".to_string()),
            host: String::new(),
            port: None,
            username: None,
            initial_path: (!rest.is_empty()).then(|| rest.to_string()),
            options: Vec::new(),
            path_style: false,
        }),
        "s3" | "s3c" | "minio" | "minios" | "wasabi" => {
            // For S3 the `user@` slot is the region, not a user.
            let (region, host, port) = split_authority(authority);
            if host.is_empty() {
                return None;
            }
            let http = scheme == "minio";
            let path_style = matches!(scheme, "minio" | "minios");
            // Prefer the explicit scheme token; fall back to endpoint host
            // inference for a custom/unknown host.
            let mut pid = crate::bridge_shared::map_s3_provider(scheme);
            if pid == "custom-s3" {
                pid = crate::bridge_shared::map_s3_provider_from_endpoint(&host);
            }
            // `amazon.com` is Duplicacy's spelling of AWS. AWS stays implicit:
            // an explicit endpoint switches the S3 connection to path-style,
            // which AWS refuses for newer buckets.
            let aws = host == "amazon.com"
                || crate::bridge_shared::map_s3_provider_from_endpoint(&host) == "amazon-s3";
            let authority = match port {
                Some(p) => format!("{host}:{p}"),
                None => host.clone(),
            };
            // `host` stays the bare authority (what the profile list shows);
            // the scheme travels in `options.endpoint`, which the S3
            // connection reads first, as a MinIO profile made in the GUI does.
            let endpoint =
                (!aws).then(|| format!("{}://{authority}", if http { "http" } else { "https" }));
            let host_field = if aws { String::new() } else { authority };
            let bucket = path.split('/').next().unwrap_or("").to_string();
            Some(ParsedStorage {
                protocol: "s3",
                provider_id: Some(if aws { "amazon-s3" } else { pid }.to_string()),
                host: host_field,
                // The S3 connection adds a stored port that differs from the
                // scheme default to the endpoint: keep them consistent.
                port: Some(port.unwrap_or(if http { 80 } else { 443 })),
                username: None,
                initial_path: (!path.is_empty()).then(|| path.to_string()),
                options: vec![
                    ("endpoint", endpoint),
                    ("region", region),
                    ("bucket", Some(bucket).filter(|b| !b.is_empty())),
                ],
                path_style,
            })
        }
        "sftp" => {
            let (user, host, port) = split_authority(authority);
            // Duplicacy: `host/rel` is relative to the home, `host//abs` absolute.
            let initial_path = (!path.is_empty()).then(|| path.to_string());
            Some(ParsedStorage {
                protocol: "sftp",
                provider_id: None,
                host,
                port,
                username: user,
                initial_path,
                options: Vec::new(),
                path_style: false,
            })
        }
        "webdav" | "webdav-http" => {
            let (user, host, port) = split_authority(authority);
            let scheme = if scheme == "webdav" { "https" } else { "http" };
            let authority = match port {
                Some(p) => format!("{host}:{p}"),
                None => host,
            };
            // The storage path is part of the WebDAV URL, not a start folder.
            let path = path.trim_end_matches('/');
            let url = if path.is_empty() {
                format!("{scheme}://{authority}")
            } else {
                format!("{scheme}://{authority}/{path}")
            };
            Some(ParsedStorage {
                protocol: "webdav",
                provider_id: Some("custom-webdav".to_string()),
                host: url,
                port: Some(port.unwrap_or(if scheme == "https" { 443 } else { 80 })),
                username: user,
                initial_path: None,
                options: Vec::new(),
                path_style: false,
            })
        }
        // gcd / one / dropbox -> OAuth, handled as a skipped remote by caller
        _ => None,
    }
}

// ============ Public surface ============

/// A Duplicacy storage entry that could not be turned into a profile.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicacySkippedRemote {
    pub name: String,
    pub kind: String,
    pub reason: String,
}

/// Result of importing a `.duplicacy/preferences` file.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicacyImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<DuplicacySkippedRemote>,
    pub source_path: String,
    pub total_remotes: usize,
}

/// Default config path. Duplicacy has NO global config: preferences live at
/// `<working-dir>/.duplicacy/preferences`, one per repository. We return
/// `None` so the caller knows it must pass the repo's preferences path
/// explicitly, EXCEPT when `DUPLICACY_REPOSITORY` points at a working dir,
/// in which case we join `.duplicacy/preferences` (returned only if it
/// exists).
pub fn default_duplicacy_config_path() -> Option<PathBuf> {
    if let Ok(repo) = std::env::var("DUPLICACY_REPOSITORY") {
        if !repo.is_empty() {
            let p = PathBuf::from(repo).join(".duplicacy").join("preferences");
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

/// Resolve a secret for `key` of storage `name`: prefer the in-file `keys`
/// map (plaintext), fall back to the injected env lookup under
/// `DUPLICACY_<NAME>_<KEY>` (both uppercased).
fn resolve_secret(
    name: &str,
    keys: &HashMap<String, String>,
    key: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(v) = keys.get(key) {
        if !v.is_empty() {
            return Some(v.clone());
        }
    }
    let env_key = format!("DUPLICACY_{}_{}", name.to_uppercase(), key.to_uppercase());
    env(&env_key).filter(|v| !v.is_empty())
}

/// Import every bridgeable storage from a `.duplicacy/preferences` file.
///
/// Uses `std::env::var` for the `DUPLICACY_<NAME>_<KEY>` fallback. For
/// deterministic tests use [`import_duplicacy_with_env`].
pub fn import_duplicacy(path: &Path) -> Result<DuplicacyImportResult, String> {
    import_duplicacy_with_env(path, &|k| std::env::var(k).ok())
}

/// Import with an injectable env lookup (testability).
pub fn import_duplicacy_with_env(
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<DuplicacyImportResult, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read preferences: {e}"))?;
    let list: Vec<DupStorage> =
        serde_json::from_str(&raw).map_err(|e| format!("parse preferences: {e}"))?;

    let total_remotes = list.len();
    let mut servers = Vec::new();
    let mut skipped = Vec::new();

    for st in list {
        let parsed = parse_storage_url(&st.storage);
        let Some(ParsedStorage {
            protocol: proto,
            provider_id: pid,
            host,
            port: url_port,
            username: url_user,
            initial_path: path_opt,
            options: url_opts,
            path_style: url_path_style,
        }) = parsed
        else {
            // Unknown scheme: OAuth providers (gcd/one/dropbox) get the
            // OAuth reason; anything else is reported as unsupported.
            let scheme = st
                .storage
                .split_once("://")
                .map(|(s, _)| s.to_string())
                .unwrap_or_else(|| st.storage.clone());
            let reason = match scheme.as_str() {
                "gcd" | "one" | "dropbox" => {
                    "OAuth: provider-issued token, manual re-auth".to_string()
                }
                other => format!("unsupported duplicacy storage scheme: {other}"),
            };
            skipped.push(DuplicacySkippedRemote {
                name: st.name.clone(),
                kind: scheme,
                reason,
            });
            continue;
        };

        // Resolve username + credential per backend, secret policy aware.
        let (username, credential, mut extra_opts): BackendSecret = match (proto, pid.as_deref()) {
            ("s3", Some("backblaze-b2")) => (
                resolve_secret(&st.name, &st.keys, "b2_id", env).unwrap_or_default(),
                resolve_secret(&st.name, &st.keys, "b2_key", env),
                Vec::new(),
            ),
            ("s3", _) => (
                resolve_secret(&st.name, &st.keys, "s3_id", env).unwrap_or_default(),
                resolve_secret(&st.name, &st.keys, "s3_secret", env),
                Vec::new(),
            ),
            ("sftp", _) => {
                // ssh_key_file referenced -> store path only, no key bytes,
                // no credential. Otherwise ssh_password.
                if let Some(keyfile) = resolve_secret(&st.name, &st.keys, "ssh_key_file", env) {
                    (
                        String::new(),
                        None,
                        vec![("private_key_path", Some(keyfile))],
                    )
                } else {
                    (
                        String::new(),
                        resolve_secret(&st.name, &st.keys, "ssh_password", env),
                        Vec::new(),
                    )
                }
            }
            // webdav and any other resolved protocol use a generic password.
            _ => (
                String::new(),
                resolve_secret(&st.name, &st.keys, "password", env),
                Vec::new(),
            ),
        };

        // SFTP and WebDAV carry their user in the storage URL, not in `keys`.
        let username = if username.is_empty() {
            url_user.unwrap_or_default()
        } else {
            username
        };
        let mut url_opts = url_opts;

        // Secret-policy bookkeeping: a missing credential means either an
        // SSH key file is referenced (path only, no bytes) or the secret
        // lives in the runtime env. Both leave the credential unset, so the
        // profile is flagged as not carrying a stored credential.
        let key_file_referenced = extra_opts.iter().any(|(k, _)| *k == "private_key_path");
        let has_stored_credential = if credential.is_none() {
            Some(false)
        } else {
            None
        };
        if credential.is_none() && !key_file_referenced {
            tracing::warn!(
                "[duplicacy import] '{}' ({}): no in-file/env secret, \
                 credential left empty (secret in env at runtime)",
                st.name,
                st.storage
            );
        }

        // options: repo awareness (policy v1: data only, no logic).
        let mut opt_pairs: Vec<(&str, Option<String>)> = vec![
            ("repo_kind", Some("duplicacy".to_string())),
            ("repo_id", Some(st.name.clone())),
        ];
        opt_pairs.append(&mut extra_opts);
        opt_pairs.append(&mut url_opts);
        let mut options_map = crate::bridge_shared::json_map(&opt_pairs);
        // A boolean, as the GUI stores it: `provider_connect` takes
        // `path_style: Option<bool>` and refuses the string "true".
        if url_path_style {
            options_map.insert("pathStyle".to_string(), serde_json::Value::Bool(true));
        }
        let options = serde_json::Value::Object(options_map);

        let id = format!(
            "duplicacy-{}-{}",
            st.name.to_lowercase().replace(' ', "-"),
            &crate::bridge_shared::uuid_v4()[..8]
        );

        servers.push(ServerProfileExport {
            id,
            name: format!("Duplicacy {}", st.name),
            host,
            port: url_port.unwrap_or_else(|| crate::bridge_shared::default_port_for(proto)),
            username,
            protocol: Some(proto.to_string()),
            initial_path: path_opt,
            local_initial_path: None,
            color: None,
            last_connected: None,
            options: Some(options),
            provider_id: pid,
            credential,
            has_stored_credential,
            public_url_base: None,
            ..Default::default()
        });
    }

    Ok(DuplicacyImportResult {
        servers,
        skipped,
        source_path: path.display().to_string(),
        total_remotes,
    })
}

// ============ Export ============

/// A server profile to export as a Duplicacy storage entry.
///
/// Mirrors `rclone_import::RcloneExportServer`. The secret is fetched from
/// the vault separately and passed via `passwords` keyed by `name`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicacyExportServer {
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

/// A profile's Duplicacy `storage` URL and `keys` block, or why it has none.
fn duplicacy_storage_for(
    server: &DuplicacyExportServer,
    secret: Option<&str>,
) -> Result<(String, serde_json::Value), String> {
    let proto = server.protocol.as_deref().unwrap_or("");
    let path = server.initial_path.clone().unwrap_or_default();
    // Native B2 has its own `b2://` form, which names no server.
    let native_b2 = crate::bridge_shared::is_native_b2(proto, server.provider_id.as_deref());
    let endpoint = if native_b2 {
        None
    } else {
        crate::bridge_shared::resolve_export_endpoint(
            proto,
            &server.host,
            server.port,
            &server.username,
            server.options.as_ref(),
            server.provider_id.as_deref(),
        )?
    };
    let opt = |k: &str| {
        server
            .options
            .as_ref()
            .and_then(|v| v.get(k))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    match (proto, server.provider_id.as_deref()) {
        ("s3", _) if native_b2 => Ok((
            format!("b2://{}", opt("bucket").unwrap_or(path)),
            serde_json::json!({
                "b2_id": server.username,
                "b2_key": secret.unwrap_or(""),
            }),
        )),
        ("s3", _) => {
            // s3://[region@]host/bucket/path (HTTPS, virtual-host); Duplicacy
            // spells path-style as minio:// (HTTP) or minios:// (HTTPS). No
            // endpoint of its own: AWS, `amazon.com` in Duplicacy's syntax.
            let (scheme, host) = match &endpoint {
                // Duplicacy reads the bucket right after the host.
                Some(ep) if !ep.path.is_empty() => {
                    return Err("Duplicacy cannot preserve an S3 endpoint base path".to_string())
                }
                Some(ep) if ep.s3_path_style => {
                    (if ep.is_tls() { "minios" } else { "minio" }, ep.authority())
                }
                Some(ep) if !ep.is_tls() => {
                    return Err(format!(
                        "cleartext S3 endpoint {} with virtual-host buckets: \
                         Duplicacy's s3:// is HTTPS only",
                        ep.base_url()
                    ))
                }
                Some(ep) => ("s3", ep.authority()),
                None => ("s3", "amazon.com".to_string()),
            };
            let region = crate::bridge_shared::s3_export_region(
                &server.host,
                server.options.as_ref(),
                server.provider_id.as_deref(),
            )
            .or_else(|| opt("region"))
            .map(|r| format!("{r}@"))
            .unwrap_or_default();
            // Bucket, then the start folder inside it when that is not the bucket itself.
            let bucket = opt("bucket");
            let tail = match &bucket {
                Some(b) => {
                    let p = path.trim_matches('/');
                    if p.is_empty() || p == b || p.starts_with(&format!("{b}/")) {
                        if p.is_empty() {
                            b.clone()
                        } else {
                            p.to_string()
                        }
                    } else {
                        format!("{b}/{p}")
                    }
                }
                None => path.trim_matches('/').to_string(),
            };
            Ok((
                format!("{scheme}://{region}{host}/{tail}"),
                serde_json::json!({
                    "s3_id": server.username,
                    "s3_secret": secret.unwrap_or(""),
                }),
            ))
        }
        ("sftp", _) => {
            // Preserve a key-file reference if the profile carried
            // one; otherwise emit ssh_password.
            let key_path = server
                .options
                .as_ref()
                .and_then(|v| v.as_object())
                .and_then(|m| m.get("private_key_path"))
                .and_then(|v| v.as_str());
            let keys = if let Some(kp) = key_path {
                serde_json::json!({ "ssh_key_file": kp })
            } else {
                serde_json::json!({ "ssh_password": secret.unwrap_or("") })
            };
            // Duplicacy reads `sftp://` with the regex
            // `^([\w-]+)://([\w\-@\.\!]+@)?([^/]+)(/(.+))?` and splits the port
            // at the first `:` of the server. A user outside that class makes
            // the whole `user@host` the server, and a `:` in it then names a
            // host and a port of its own; an IPv6 address has no form.
            let host = match crate::bridge_shared::url_authority_host(&server.host)? {
                crate::bridge_shared::UrlAuthorityHost::Name(name) => name,
                crate::bridge_shared::UrlAuthorityHost::Ipv6(_) => {
                    return Err("its host is an IPv6 address, which a Duplicacy sftp:// storage URL cannot name (Duplicacy splits the port at the first `:`); use a host name for it".to_string())
                }
            };
            if let Some(c) = server
                .username
                .chars()
                .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '@' | '.' | '!')))
            {
                return Err(format!(
                    "its user name holds {c:?}, which a Duplicacy sftp:// storage URL cannot carry (Duplicacy would read part of it as the server); export a profile whose user has only letters, digits and _ - @ . !"
                ));
            }
            let authority = if server.port == 22 || server.port == 0 {
                host
            } else {
                format!("{}:{}", host, server.port)
            };
            let userinfo = if server.username.is_empty() {
                String::new()
            } else {
                format!("{}@", server.username)
            };
            // Duplicacy refuses an sftp storage with no directory ("The SFTP
            // storage directory can't be empty"): a profile with no start
            // folder has no Duplicacy form.
            // AeroFTP reads `~` and `~/x` under the login folder (`~//x` is
            // `<home>//x`); Duplicacy reads `host/x` from the home, `host/.`
            // as the home itself, and `~` as a folder of that name, so the
            // home is written as a folder relative to it, never as `/x`.
            let path = match path.strip_prefix('~') {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                    match rest.trim_start_matches('/') {
                        "" => ".",
                        rest => rest,
                    }
                }
                _ => path.as_str(),
            };
            if path.is_empty() {
                return Err("it has no start folder, and Duplicacy refuses an sftp storage with no directory; set the folder that holds the storage and export again".to_string());
            }
            // Duplicacy's sftp backend trims the trailing slashes and then
            // reads the first character: a folder of slashes only (`/`)
            // leaves nothing, and it fails on it.
            if path.trim_matches('/').is_empty() {
                return Err("its start folder is the root (`/`), which a Duplicacy sftp storage cannot name; set the folder that holds the storage and export again".to_string());
            }
            // Duplicacy's storage regex (`(/(.+))?`, Go's `.` stopping only
            // at `\n`) ends the folder at a line feed: the rest would be
            // dropped, and another folder opened. Any other character, a tab
            // too, reaches the SFTP connection as written.
            if path.contains('\n') {
                return Err("its start folder holds a line feed, which ends a Duplicacy storage URL (the rest of the folder would be dropped, and another folder would open); rename the folder and export again".to_string());
            }
            // Duplicacy reads `host/rel` from the home and `host//abs` as
            // absolute: an absolute start folder keeps its leading slash.
            Ok((format!("sftp://{userinfo}{authority}/{path}"), keys))
        }
        ("webdav", _) => {
            let ep = endpoint.ok_or_else(|| "WebDAV profile has no server URL".to_string())?;
            let scheme = if ep.is_tls() { "webdav" } else { "webdav-http" };
            // Duplicacy decodes nothing: it requests `https://host/` + this
            // path as written and matches the server's hrefs against it byte
            // for byte. Go keeps an escape on the wire only while the whole
            // path is validly encoded, so a raw space would turn the host's
            // `%2F` back into `/`. The endpoint path is already in URL form;
            // the start folder is encoded as the WebDAV connection sends it.
            let mut full = ep.path.trim_start_matches('/').to_string();
            let start =
                crate::providers::webdav::WebDavProvider::encode_path(path.trim_matches('/'));
            if !start.is_empty() {
                if !full.is_empty() {
                    full.push('/');
                }
                full.push_str(&start);
            }
            Ok((
                format!("{scheme}://{}@{}/{}", server.username, ep.authority(), full),
                serde_json::json!({ "password": secret.unwrap_or("") }),
            ))
        }
        (other, _) => Err(format!("protocol {other:?} has no Duplicacy storage form")),
    }
}

/// Export profiles to a `.duplicacy/preferences` JSON array.
///
/// Duplicacy's preferences IS an array, so every exportable profile becomes
/// one entry. A profile with no Duplicacy storage form is reported as
/// skipped with the reason, without aborting the batch. The storage URL is
/// built from the endpoint the connection uses
/// ([`crate::bridge_shared::resolve_export_endpoint`]). The file is written
/// `0600` via `atomic_write_600` because the `keys` block carries plaintext
/// secrets.
pub fn export_duplicacy(
    servers: &[DuplicacyExportServer],
    passwords: &HashMap<String, String>,
    out: &Path,
) -> Result<crate::bridge_shared::BridgeExportOutcome, String> {
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut outcome = crate::bridge_shared::BridgeExportOutcome::default();

    for server in servers {
        let secret = crate::bridge_shared::export_secret(passwords, &server.id);
        let (url, keys) = match duplicacy_storage_for(server, secret) {
            Ok(v) => v,
            Err(reason) => {
                outcome.skip(&server.name, reason);
                continue;
            }
        };

        // Duplicacy picks a storage by `name` (`-storage <name>`), so every
        // entry needs its own; the first keeps "default", the one Duplicacy
        // uses without a flag. Snapshot ids take no spaces.
        let token: String = server
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let token = token.trim_matches('-').to_string();
        let token = if token.is_empty() {
            "aeroftp".to_string()
        } else {
            token
        };
        let mut name = if entries.is_empty() {
            "default".to_string()
        } else {
            token.clone()
        };
        let mut n = 2;
        while entries.iter().any(|e| e["name"] == name.as_str()) {
            name = format!("{token}-{n}");
            n += 1;
        }

        entries.push(serde_json::json!({
            "name": name,
            "id": token,
            "repository": "",
            "storage": url,
            "encrypted": true,
            "keys": keys,
        }));
    }

    let body = serde_json::to_vec_pretty(&serde_json::Value::Array(entries.clone()))
        .map_err(|e| format!("serialize preferences: {e}"))?;
    outcome.exported = entries.len();
    crate::bridge_shared::write_export(outcome.exported, out, &body)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backblaze_s3_and_native_b2_keep_their_backend_and_credentials() {
        for (storage, provider_id, user, secret, key) in [
            (
                "s3://s3.us-west-004.backblazeb2.com/bucket",
                "backblaze",
                "s3-key-id",
                "synthetic-s3-secret",
                "s3_id",
            ),
            (
                "b2://bucket",
                "backblaze-b2",
                "native-key-id",
                "synthetic-native-secret",
                "b2_id",
            ),
        ] {
            let fixture = serde_json::json!([{
                "name":"backblaze", "id":"synthetic", "repository":"", "encrypted":true,
                "storage":storage,
                "keys":{"s3_id":"s3-key-id", "s3_secret":"synthetic-s3-secret",
                        "b2_id":"native-key-id", "b2_key":"synthetic-native-secret"}
            }]);
            let root = tempfile::tempdir().unwrap();
            let input = root.path().join("preferences");
            std::fs::write(&input, fixture.to_string()).unwrap();
            let imported = import_duplicacy_with_env(&input, &|_| None).unwrap();
            let profile = &imported.servers[0];
            assert_eq!(profile.provider_id.as_deref(), Some(provider_id));
            assert_eq!(profile.username, user);
            assert_eq!(profile.credential.as_deref(), Some(secret));
            let export: DuplicacyExportServer =
                serde_json::from_value(serde_json::to_value(profile).unwrap()).unwrap();
            let (url, keys) = duplicacy_storage_for(&export, Some(secret)).unwrap();
            assert_eq!(
                url.starts_with("b2://"),
                provider_id == "backblaze-b2",
                "{url}"
            );
            assert_eq!(keys[key], user);
            assert!(keys
                .get(if key == "s3_id" { "b2_id" } else { "s3_id" })
                .is_none());
        }
    }

    const FIXTURE: &str = r#"[
      { "name":"b2store", "id":"snap-b2", "repository":"", "encrypted":true,
        "storage":"b2://my-bucket",
        "keys":{ "b2_id":"002abc", "b2_key":"K0secret", "password":"repopw" } },
      { "name":"s3store", "id":"snap-s3", "repository":"", "encrypted":true,
        "storage":"s3://s3.wasabisys.com/backups/host1",
        "keys":{ "s3_id":"AKIA1", "s3_secret":"S3SEC", "password":"repopw2" } },
      { "name":"sshstore", "id":"snap-ssh", "repository":"", "encrypted":true,
        "storage":"sftp://deploy@nas.example.com/srv/backup",
        "keys":{ "ssh_password":"sshpw" } },
      { "name":"gdrive", "id":"snap-g", "repository":"", "encrypted":true,
        "storage":"gcd://my-gdrive",
        "keys":{ } }
    ]"#;

    fn write_tmp(content: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dup-test-{}", crate::bridge_shared::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("preferences");
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn parses_b2_s3_sftp_and_skips_oauth() {
        let p = write_tmp(FIXTURE);
        let r = import_duplicacy_with_env(&p, &|_| None).unwrap();
        assert_eq!(r.total_remotes, 4);
        assert_eq!(r.servers.len(), 3);
        assert_eq!(r.skipped.len(), 1);

        let b2 = r
            .servers
            .iter()
            .find(|s| s.name == "Duplicacy b2store")
            .unwrap();
        assert_eq!(b2.protocol.as_deref(), Some("s3"));
        assert_eq!(b2.provider_id.as_deref(), Some("backblaze-b2"));
        assert_eq!(b2.host, "");
        assert_eq!(b2.initial_path.as_deref(), Some("my-bucket"));
        assert_eq!(b2.username, "002abc");
        assert_eq!(b2.credential.as_deref(), Some("K0secret"));
        assert_eq!(b2.port, 443);

        let s3 = r
            .servers
            .iter()
            .find(|s| s.name == "Duplicacy s3store")
            .unwrap();
        assert_eq!(s3.provider_id.as_deref(), Some("wasabi"));
        assert_eq!(s3.host, "s3.wasabisys.com");
        assert_eq!(s3.initial_path.as_deref(), Some("backups/host1"));
        assert_eq!(s3.username, "AKIA1");
        assert_eq!(s3.credential.as_deref(), Some("S3SEC"));

        let ssh = r
            .servers
            .iter()
            .find(|s| s.name == "Duplicacy sshstore")
            .unwrap();
        assert_eq!(ssh.protocol.as_deref(), Some("sftp"));
        assert_eq!(ssh.host, "nas.example.com");
        // Duplicacy reads `host/srv/backup` relative to the home (absolute is
        // `host//srv/backup`), and the `user@` of the URL is the SSH user.
        assert_eq!(ssh.initial_path.as_deref(), Some("srv/backup"));
        assert_eq!(ssh.username, "deploy");
        assert_eq!(ssh.credential.as_deref(), Some("sshpw"));
        assert_eq!(ssh.port, 22);

        let sk = &r.skipped[0];
        assert_eq!(sk.name, "gdrive");
        assert_eq!(sk.kind, "gcd");
        assert_eq!(sk.reason, "OAuth: provider-issued token, manual re-auth");

        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn tolerates_explicit_null_keys_from_real_duplicacy() {
        // Verbatim shape real Duplicacy writes for a local-backend repo and
        // for any storage with no saved password: `"keys": null`. Before the
        // de_null_or_map fix this aborted the entire parse with
        // "invalid type: null, expected a map".
        let real = r#"[
          { "name":"default", "id":"snapid", "repository":"",
            "storage":"/tmp/dup-local-store", "encrypted":false,
            "no_backup":false, "keys":null, "filters":"" },
          { "name":"s3null", "id":"snap2", "repository":"",
            "storage":"s3://s3.wasabisys.com/bk", "encrypted":true,
            "keys":null }
        ]"#;
        let p = write_tmp(real);
        let r = import_duplicacy_with_env(&p, &|k| match k {
            "DUPLICACY_S3NULL_S3_ID" => Some("AKIAENV".into()),
            "DUPLICACY_S3NULL_S3_SECRET" => Some("ENVSEC".into()),
            _ => None,
        })
        .expect("null keys must not abort the parse");
        assert_eq!(r.total_remotes, 2);
        // local path -> skipped (not a server), s3 -> imported via env creds
        let s3 = r
            .servers
            .iter()
            .find(|s| s.name == "Duplicacy s3null")
            .expect("s3 entry imported despite keys:null");
        assert_eq!(s3.username, "AKIAENV");
        assert_eq!(s3.credential.as_deref(), Some("ENVSEC"));
        assert!(r.skipped.iter().any(|s| s.name == "default"));
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn env_fallback_supplies_missing_secret() {
        // keys empty -> the b2_key must come from the injected env closure.
        let fixture = r#"[
          { "name":"default", "id":"s", "repository":"", "encrypted":true,
            "storage":"b2://bkt", "keys":{ } }
        ]"#;
        let p = write_tmp(fixture);
        let env = |k: &str| match k {
            "DUPLICACY_DEFAULT_B2_ID" => Some("envid".to_string()),
            "DUPLICACY_DEFAULT_B2_KEY" => Some("envkey".to_string()),
            _ => None,
        };
        let r = import_duplicacy_with_env(&p, &env).unwrap();
        assert_eq!(r.servers.len(), 1);
        let s = &r.servers[0];
        assert_eq!(s.username, "envid");
        assert_eq!(s.credential.as_deref(), Some("envkey"));
        assert!(s.has_stored_credential.is_none());
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn secret_policy_env_only_leaves_credential_none() {
        // No keys, no env -> credential None + has_stored_credential Some(false).
        let fixture = r#"[
          { "name":"default", "id":"s", "repository":"", "encrypted":true,
            "storage":"b2://bkt", "keys":{ } }
        ]"#;
        let p = write_tmp(fixture);
        let r = import_duplicacy_with_env(&p, &|_| None).unwrap();
        let s = &r.servers[0];
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn round_trip_import_export_import_idempotent() {
        let p = write_tmp(FIXTURE);
        let r1 = import_duplicacy_with_env(&p, &|_| None).unwrap();

        // import -> export
        let mut passwords = HashMap::new();
        let export_servers: Vec<DuplicacyExportServer> = r1
            .servers
            .iter()
            .map(|s| {
                if let Some(c) = &s.credential {
                    passwords.insert(s.id.clone(), c.clone());
                }
                DuplicacyExportServer {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    host: s.host.clone(),
                    port: s.port,
                    username: s.username.clone(),
                    protocol: s.protocol.clone(),
                    options: s.options.clone(),
                    provider_id: s.provider_id.clone(),
                    initial_path: s.initial_path.clone(),
                }
            })
            .collect();

        let out_dir =
            std::env::temp_dir().join(format!("dup-rt-{}", crate::bridge_shared::uuid_v4()));
        std::fs::create_dir_all(&out_dir).unwrap();
        let out = out_dir.join("preferences");
        let n = export_duplicacy(&export_servers, &passwords, &out).unwrap();
        assert_eq!(n.exported, 3); // b2 + s3 + sftp, oauth was already skipped
        assert!(n.skipped.is_empty());

        // export -> import again, assert metadata idempotence (b2 + s3)
        let r2 = import_duplicacy_with_env(&out, &|_| None).unwrap();
        let pick = |res: &DuplicacyImportResult, pid: &str| {
            res.servers
                .iter()
                .find(|s| s.provider_id.as_deref() == Some(pid))
                .map(|s| {
                    (
                        s.protocol.clone(),
                        s.host.clone(),
                        s.username.clone(),
                        s.initial_path.clone(),
                        s.credential.clone(),
                    )
                })
                .unwrap()
        };
        assert_eq!(pick(&r1, "backblaze-b2"), pick(&r2, "backblaze-b2"));
        assert_eq!(pick(&r1, "wasabi"), pick(&r2, "wasabi"));

        let _ = std::fs::remove_dir_all(p.parent().unwrap());
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn default_path_none_without_env() {
        // Process-wide env: serialised with every other test that edits it.
        let _env = crate::test_env::lock();
        std::env::remove_var("DUPLICACY_REPOSITORY");
        assert!(default_duplicacy_config_path().is_none());
    }

    #[test]
    fn default_path_env_override() {
        // Process-wide env: serialised with every other test that edits it.
        let _env = crate::test_env::lock();
        // Build a working dir with .duplicacy/preferences and point the env
        // var at it; default path must resolve to that file, then None when
        // the file is absent.
        let work =
            std::env::temp_dir().join(format!("dup-env-{}", crate::bridge_shared::uuid_v4()));
        let dup = work.join(".duplicacy");
        std::fs::create_dir_all(&dup).unwrap();
        let pref = dup.join("preferences");
        std::fs::write(&pref, "[]").unwrap();

        std::env::set_var("DUPLICACY_REPOSITORY", &work);
        let resolved = default_duplicacy_config_path();
        std::env::remove_var("DUPLICACY_REPOSITORY");
        assert_eq!(resolved.as_deref(), Some(pref.as_path()));

        let _ = std::fs::remove_dir_all(&work);
    }

    /// Two profiles of one name (a list saved before names were unique) were
    /// already two storages, but both carried the second one's secret.
    #[test]
    fn two_profiles_of_one_name_export_as_two_storages_each_with_its_own_secret() {
        let (servers, passwords) = crate::bridge_shared::two_profiles_named_lab::<
            DuplicacyExportServer,
        >(
            serde_json::json!({"host": "", "port": 443, "username": "AKA", "protocol": "s3", "providerId": "minio", "options": {"endpoint": "https://a.example.com", "bucket": "tests", "region": "us-east-1"}}),
            serde_json::json!({"host": "", "port": 443, "username": "AKB", "protocol": "s3", "providerId": "minio", "options": {"endpoint": "https://b.example.com", "bucket": "tests", "region": "us-east-1"}}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences");
        let outcome = export_duplicacy(&servers, &passwords, &path).unwrap();
        assert_eq!(outcome.exported, 2, "{:?}", outcome.skipped);
        let entries: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let keys: Vec<(&str, &str)> = entries
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["keys"]["s3_id"].as_str().unwrap(),
                    e["keys"]["s3_secret"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            keys,
            [("AKA", "secret-a"), ("AKB", "secret-b")],
            "{entries}"
        );
    }

    /// A WebDAV storage URL is what Duplicacy requests: it appends the path
    /// as written to `https://host/` (duplicacy_webdavstorage.go:108, the
    /// segment taken verbatim at duplicacy_storage.go:370/817) and matches
    /// hrefs against it byte for byte (:268, :350). Go's `net/url` keeps the
    /// written escapes on the wire only when the whole path is validly
    /// encoded (url.go:654-664, :681, `validEncoded` :697, Go 1.26, the
    /// toolchain of duplicacy's go.mod), so the URL must be in wire form:
    /// the request AeroFTP sends for the same start folder.
    #[test]
    fn a_webdav_storage_url_is_the_request_the_profile_sends() {
        // `validEncoded` of net/url, the RFC 3986 pchar set plus `%` and `/`.
        let go_keeps = |p: &str| {
            p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@[]%/".contains(&b))
        };
        let storage = |base: &str, folder: &str| {
            let server = DuplicacyExportServer {
                id: "dav".into(),
                name: "dav".into(),
                host: format!("https://dav.example.com{base}"),
                port: 0,
                username: "u".into(),
                protocol: Some("webdav".into()),
                options: None,
                provider_id: None,
                initial_path: Some(folder.into()),
            };
            duplicacy_storage_for(&server, Some("p")).unwrap().0
        };
        let aeroftp_request = |base: &str, folder: &str| {
            crate::providers::WebDavProvider::start_folder_request_url(
                &crate::providers::ProviderConfig {
                    name: "dav".into(),
                    provider_type: crate::providers::ProviderType::WebDav,
                    host: format!("https://dav.example.com{base}"),
                    port: None,
                    username: Some("u".into()),
                    password: None,
                    initial_path: Some(folder.into()),
                    extra: HashMap::new(),
                },
            )
        };
        assert_eq!(
            storage("/a%2Fb", "/my docs"),
            "webdav://u@dav.example.com/a%2Fb/my%20docs"
        );
        for base in ["", "/dav", "/a%2Fb", "/my%20dav", "/50%25"] {
            for folder in ["/my docs", "/50% off/c d#1", "/caf\u{e9}", "/docs"] {
                let url = storage(base, folder);
                let path = url.strip_prefix("webdav://u@dav.example.com/").unwrap();
                assert!(go_keeps(path), "{base} {folder}: {url}");
                assert_eq!(
                    format!("https://dav.example.com/{path}/"),
                    format!("{}/", aeroftp_request(base, folder).trim_end_matches('/')),
                    "{base} {folder}"
                );
            }
        }
    }

    /// Duplicacy's `CreateStorage` reads an `sftp://` storage with this regex
    /// (Go RE2, `\w` is ASCII) and splits the port at the first `:` of the
    /// server: `(user, server, port, folder)`.
    fn duplicacy_reads_sftp(storage: &str) -> Option<(String, String, u32, String)> {
        let re = regex::Regex::new(r"^([\w-]+)://((?-u:[\w\-@\.\!])+@)?([^/]+)(/(.+))?").unwrap();
        let m = re.captures(storage)?;
        let user = m.get(2).map_or("", |u| u.as_str());
        let user = user.strip_suffix('@').unwrap_or(user).to_string();
        let server = m.get(3)?.as_str();
        let (server, port) = match server.find(':') {
            Some(i) => (&server[..i], server[i + 1..].parse().unwrap_or(0)),
            None => (server, 22),
        };
        Some((
            user,
            server.to_string(),
            port,
            m.get(5)?.as_str().to_string(),
        ))
    }

    /// A raw `good.example@evil.example` host made Duplicacy open
    /// `evil.example`, and a user outside its regex class made the whole
    /// `user@host` the server. Such profiles are refused; a host name with a
    /// user that has an `@` (a hosting login) still goes out, and Duplicacy
    /// reads back the server, port, user and folder the profile names.
    #[test]
    fn an_sftp_storage_names_the_server_the_profile_names() {
        let storage = |host: &str, port: u32, user: &str| {
            let server = DuplicacyExportServer {
                id: "s".into(),
                name: "s".into(),
                host: host.into(),
                port,
                username: user.into(),
                protocol: Some("sftp".into()),
                options: None,
                provider_id: None,
                initial_path: Some("/srv/backup".into()),
            };
            duplicacy_storage_for(&server, Some("p")).map(|(url, _)| url)
        };
        for (host, port, user) in [
            ("nas.example.com", 22, "deploy"),
            ("nas.example.com", 2222, "web@example.com"),
            ("10.0.0.5", 0, "a.b-c_d!"),
            ("nas.example.com", 22, ""),
        ] {
            let url = storage(host, port, user).unwrap();
            let read = duplicacy_reads_sftp(&url).unwrap_or_else(|| panic!("{url}"));
            let port = if port == 0 { 22 } else { port };
            assert_eq!(
                read,
                (user.into(), host.into(), port, "/srv/backup".into()),
                "{url}"
            );
        }
        // What Duplicacy would have opened with the host written raw.
        assert_eq!(
            duplicacy_reads_sftp("sftp://u@good.example@evil.example//srv").map(|r| r.1),
            Some("evil.example".into())
        );
        for host in [
            "good.example@evil.example",
            "evil.example/x",
            "h.example:2222",
            "h.example?x",
            "h.example#x",
            "[evil]h",
            "h%2eexample",
        ] {
            let reason = storage(host, 22, "u").unwrap_err();
            assert!(reason.starts_with("its host holds"), "{host}: {reason}");
        }
        assert!(storage("", 22, "u")
            .unwrap_err()
            .starts_with("its host is empty"));
        // No start folder: Duplicacy refuses an sftp storage with no
        // directory, so the profile is not exported as one.
        let at = |folder: Option<&str>| DuplicacyExportServer {
            id: "s".into(),
            name: "s".into(),
            host: "nas.example.com".into(),
            port: 22,
            username: "deploy".into(),
            protocol: Some("sftp".into()),
            options: None,
            provider_id: None,
            initial_path: folder.map(str::to_string),
        };
        let reason = duplicacy_storage_for(&at(None), Some("p")).unwrap_err();
        assert!(reason.starts_with("it has no start folder"), "{reason}");
        for (folder, why) in [
            ("/", "its start folder is the root"),
            ("//", "its start folder is the root"),
            ("/srv/backup\nother", "its start folder holds a line feed"),
        ] {
            let reason = duplicacy_storage_for(&at(Some(folder)), Some("p")).unwrap_err();
            assert!(reason.starts_with(why), "{folder:?}: {reason}");
        }
        for folder in ["/srv/backup", "srv/backup"] {
            assert!(
                duplicacy_storage_for(&at(Some(folder)), Some("p")).is_ok(),
                "{folder}"
            );
        }
        // AeroFTP's `~` and `~/x` are under the login folder (`~//x` is
        // `<home>//x`): Duplicacy reads `host/x` from the home and `host/.`
        // as the home, so the folder is written relative to it, never as an
        // absolute `/x`.
        for (folder, end) in [
            ("~/repo", "nas.example.com/repo"),
            ("~//repo", "nas.example.com/repo"),
            ("~", "nas.example.com/."),
            ("~/", "nas.example.com/."),
            ("~bob/repo", "nas.example.com/~bob/repo"),
        ] {
            let (url, _) = duplicacy_storage_for(&at(Some(folder)), Some("p")).unwrap();
            assert!(url.ends_with(end), "{folder}: {url}");
            // An absolute folder is written `host//x`.
            assert!(!url.contains(".com//"), "{folder}: {url}");
        }
        // A tab, a carriage return: Duplicacy's `.` reads them, and the
        // folder reaches SFTP whole.
        for folder in ["srv\tx", "/srv/a\rb"] {
            let (url, _) = duplicacy_storage_for(&at(Some(folder)), Some("p")).unwrap();
            assert!(url.ends_with(folder), "{folder:?}: {url:?}");
        }
        for host in ["::1", "[2001:db8::1]", "fe80::1%eth0"] {
            let reason = storage(host, 22, "u").unwrap_err();
            assert!(reason.contains("IPv6"), "{host}: {reason}");
        }
        for user in ["a:b", "a b", "a/b", "b\u{fc}ro", "a%40b", "a+b"] {
            let reason = storage("nas.example.com", 22, user).unwrap_err();
            assert!(
                reason.starts_with("its user name holds"),
                "{user:?}: {reason}"
            );
        }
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
            let server: DuplicacyExportServer = serde_json::from_value(serde_json::json!({
                "id": "w", "name": "wasabi", "host": "", "port": 443,
                "username": "AKW", "protocol": "s3", "providerId": "wasabi",
                "options": { "bucket": "b", "region": stored, "endpoint": endpoint }
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("preferences");
            let outcome = export_duplicacy(&[server], &HashMap::new(), &path).unwrap();
            assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
            let entries: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let url = entries[0]["storage"].as_str().unwrap();
            let authority = endpoint.trim_start_matches("https://");
            assert_eq!(
                url,
                format!("s3://{expected_region}@{authority}/b"),
                "{url}"
            );
            assert_eq!(
                url.matches(&format!("{expected_region}@")).count(),
                1,
                "{url}"
            );
            if expected_region != stored {
                assert!(!url.contains(stored), "{url}");
            }
        }
    }
}
