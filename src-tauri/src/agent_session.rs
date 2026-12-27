// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Agent-facing single-shot connect surface.
//!
//! Replaces the agent boilerplate of `connect → about → df → ls /` with
//! one call (`aeroftp-cli agent-connect`, MCP `aeroftp_agent_connect`)
//! that returns a payload with a per-block status. The agent reads
//! `connect.status` for the go/no-go decision and gracefully degrades on
//! `unsupported` / `unavailable` / `error` blocks (e.g. it skips
//! quota-aware suggestions when `quota.status != "ok"` but still kicks
//! off the transfer).
//!
//! Block status values: `ok`, `unsupported`, `unavailable`, `error`.

use crate::credential_store::CredentialStore;
use crate::providers::{
    ProviderConfig, ProviderError, ProviderFactory, ProviderType, StorageProvider,
    TransferOptimizationHints,
};
use crate::transfer_dag::TransferCapabilities;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Instant;

/// The metadata of a saved profile a connect needs. What an agent is shown is
/// [`profile_block`]; everything else stays in the vault.
#[derive(Debug, Clone)]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    pub protocol: String,
    pub host: String,
    /// The saved login, what the connection signs in with. It can be the API
    /// key of a Telnyx profile: show `shown_username`, never this.
    pub username: String,
    /// The name to show ([`crate::bridge_shared::shown_profile_username`]).
    pub shown_username: String,
    pub port: Option<u16>,
    pub initial_path: String,
    /// True when the saved S3 profile recorded a vaulted AWS STS session token
    /// (`hasStoredSessionToken: true`); connect fails closed if it cannot be
    /// loaded from the vault.
    pub has_stored_session_token: bool,
    /// Provider-specific options pulled from `profile.options` and
    /// flattened into the `ProviderConfig.extra` shape (snake_case
    /// string keys/values). S3 (`bucket`, `region`, `endpoint`),
    /// FTP/FTPS (`tls_mode`, `verify_cert`), SFTP
    /// (`private_key_path`, `key_passphrase`, `trust_unknown_hosts`),
    /// Azure (`container`, `endpoint`), MEGA (`mega_mode`,
    /// `save_session`), etc. Empty when the profile has no options
    /// blob.
    pub extras: HashMap<String, String>,
}

/// Flatten the profile's `options` JSON object into the snake_case
/// string map providers consume via `ProviderConfig.extra`. Skips
/// `null` and any non-scalar values; arrays/objects don't currently
/// have a representation in the `extra` map and would silently confuse
/// the provider if forwarded.
///
/// Keys go through `profile_loader::insert_profile_option`, the same
/// canonicalizer CLI and MCP use, so aliases (`webdavScheme` →
/// `tls_mode`) are not dropped the way a local camelCase rewrite did.
fn flatten_options(options: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(obj) = options.and_then(|v| v.as_object()) else {
        return out;
    };
    for (k, v) in obj {
        crate::profile_loader::insert_profile_option(&mut out, k, v);
    }
    // Both spellings canonicalize to `session_token`, so without this the map
    // iteration order alone decided which one won (a blank `sessionToken`
    // could clobber a usable `session_token`). Resolve the pair once through
    // the shared selector, like every other surface.
    if let Some(token) = crate::profile_loader::inline_s3_session_token(options) {
        out.insert("session_token".to_string(), token);
    }
    out
}

/// Stamp the saved record id last so an options-borne `profile_id` cannot
/// win (CWE-639). `or_insert` would leave a value already present in
/// `extras`, the opposite of `apply_profile_options`.
///
/// `--no-scp-fallback` holds for this connection as for any other the CLI
/// opens: it turns the fallback off whatever the profile says.
fn extras_for_connect(profile: &ProfileSummary, no_scp_fallback: bool) -> HashMap<String, String> {
    let mut extra = profile.extras.clone();
    if !profile.id.is_empty() {
        extra.insert("profile_id".to_string(), profile.id.clone());
    }
    if no_scp_fallback {
        extra.insert("allow_scp_fallback".to_string(), "false".to_string());
    }
    extra
}

#[derive(Debug)]
pub enum LookupError {
    /// Vault isn't open in the current process. Caller should ask the
    /// user to unlock before retrying.
    VaultClosed,
    /// Vault is open but the profiles blob couldn't be read or parsed.
    ProfilesUnavailable(String),
    /// Query didn't match any saved profile.
    NotFound(String),
    /// Query matched more than one profile by substring; agent should
    /// pick one of `candidates` and retry with an exact name.
    Ambiguous {
        query: String,
        candidates: Vec<String>,
    },
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VaultClosed => write!(f, "Vault not open. Unlock the vault before connecting."),
            Self::ProfilesUnavailable(e) => write!(f, "Profiles unavailable: {e}"),
            Self::NotFound(q) => write!(f, "Server '{q}' not found in saved profiles"),
            Self::Ambiguous { query, candidates } => write!(
                f,
                "Server '{query}' is ambiguous. Use an exact profile name. Matches: {}",
                candidates.join(", ")
            ),
        }
    }
}

/// Build a [`ProfileSummary`] from a raw saved-profile JSON value.
fn profile_summary_from(matched: &Value) -> ProfileSummary {
    ProfileSummary {
        id: matched
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        name: matched
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        protocol: matched
            .get("protocol")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        host: matched
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        username: matched
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        shown_username: crate::bridge_shared::shown_profile_username(matched),
        port: matched
            .get("port")
            .and_then(|v| v.as_u64())
            .map(|p| p as u16),
        // The folder the connection opens, read by the rule the CLI, the MCP
        // pool and the GUI share (`profile_loader::profile_start_folder`):
        // a hosted Nextcloud root saved by an older preset, or an old-preset
        // Jianguoyun `/dav`, is the root, `{username}` is filled.
        initial_path: crate::profile_loader::profile_start_folder(matched),
        has_stored_session_token: matched
            .get("hasStoredSessionToken")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        extras: {
            let mut extras = flatten_options(matched.get("options"));
            let protocol = matched
                .get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            crate::profile_loader::apply_saved_ftp_tls_default(&mut extras, protocol);
            extras
        },
    }
}

/// Resolve a profile by 1-based numeric selector, exact id, or exact
/// (case-insensitive) name, falling back to a unique substring match. Mirrors
/// the lookup rules in `bin/aeroftp_cli.rs::create_and_connect_for_agent` so CLI
/// and MCP agree on what "server X" means.
///
/// AGENT-01: duplicate exact display names resolve to `Ambiguous` (with ids)
/// instead of silently picking the first match. AGENT-02: the 1-based selector
/// printed by `profiles --json` is accepted directly.
pub fn lookup_profile(query: &str) -> Result<ProfileSummary, LookupError> {
    let store = CredentialStore::from_cache().ok_or(LookupError::VaultClosed)?;
    // Propagate capture errors: collapsing an Err to `None` would read the
    // legacy blob even when the account lookup failed, and a successful
    // no-account capture is represented distinctly below so an account
    // activated later cannot leak into the list read.
    let user_id = match crate::user_partitions::cli_get_active_user(&store) {
        Ok(u) => u.map(|u| u.id),
        Err(e) => return Err(LookupError::ProfilesUnavailable(e)),
    };
    lookup_profile_for_user(&store, user_id, query)
}

/// [`lookup_profile`] reading the profile list of `user_id`'s partition (the
/// legacy blob when `user_id` is `None`). The legacy blob is only re-mirrored
/// on profile writes, not on an account switch, so a lookup bound to one
/// account must not answer from a stale blob holding another account's list.
pub fn lookup_profile_for_user(
    store: &CredentialStore,
    user_id: Option<i64>,
    query: &str,
) -> Result<ProfileSummary, LookupError> {
    // A captured `None` (no account at capture time) reads the legacy blob
    // ONLY: passing it through as `None` would make mcp_list_server_profiles
    // re-read the active account at call time, so an account activated after
    // the capture would leak into the lookup.
    let list_user = user_id.or(Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT));
    let profiles: Vec<Value> = crate::user_partitions::mcp_list_server_profiles(store, list_user)
        .map_err(LookupError::ProfilesUnavailable)?;
    lookup_profile_in(&profiles, query)
}

/// The matcher of [`lookup_profile`], over an already-read profile list.
fn lookup_profile_in(profiles: &[Value], query: &str) -> Result<ProfileSummary, LookupError> {
    // AGENT-02: accept the 1-based numeric selector from `profiles --json`.
    if let Ok(idx) = query.trim().parse::<usize>() {
        if idx >= 1 {
            return match profiles.get(idx - 1) {
                Some(p) => Ok(profile_summary_from(p)),
                None => Err(LookupError::NotFound(query.to_string())),
            };
        }
    }

    let query_lower = query.to_lowercase();

    // Exact id match first: ids are unique, so this never collides.
    if let Some(p) = profiles
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()).unwrap_or("") == query)
    {
        return Ok(profile_summary_from(p));
    }

    // AGENT-01: collect ALL exact (case-insensitive) name matches. A duplicated
    // display name is reported as ambiguous with ids, not silently resolved.
    let exact_name: Vec<&Value> = profiles
        .iter()
        .filter(|p| {
            p.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase()
                == query_lower
        })
        .collect();

    let matched = match exact_name.as_slice() {
        [single] => *single,
        [] => {
            let partials: Vec<&Value> = profiles
                .iter()
                .filter(|p| {
                    p.get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&query_lower)
                })
                .collect();
            match partials.as_slice() {
                [single] => *single,
                [] => return Err(LookupError::NotFound(query.to_string())),
                many => {
                    return Err(LookupError::Ambiguous {
                        query: query.to_string(),
                        candidates: many
                            .iter()
                            .filter_map(|p| {
                                p.get("name").and_then(|v| v.as_str()).map(str::to_string)
                            })
                            .collect(),
                    });
                }
            }
        }
        many => {
            // Same display name on multiple profiles: surface ids so the agent
            // can retry deterministically with the id or the numeric selector.
            return Err(LookupError::Ambiguous {
                query: query.to_string(),
                candidates: many
                    .iter()
                    .map(|p| {
                        let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let id = p.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        format!("{name} [id={id}]")
                    })
                    .collect(),
            });
        }
    };

    Ok(profile_summary_from(matched))
}

/// Collapse `//`, drop trailing `/`, normalise empty → `/`.
/// Pure string op: no provider call.
pub fn canonicalize_path(path: &str) -> String {
    if path.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(path.len() + 1);
    let mut last_was_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if last_was_slash {
                continue;
            }
            last_was_slash = true;
        } else {
            last_was_slash = false;
        }
        out.push(ch);
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

/// Conservative per-protocol capability set. Static heuristic so CLI
/// and MCP agree without requiring the connection pool to surface
/// per-instance flags. Names mirror the `StorageProvider` trait
/// `supports_*` methods: agents that already know those flags can
/// reuse the same vocabulary.
///
/// When in doubt, a feature is OMITTED. Agents should treat this list
/// as a lower bound: if a feature is here, the protocol family
/// reliably supports it; absence means "ask the provider directly or
/// fall back to a portable code path".
pub fn capabilities_for_protocol(protocol: &str) -> Vec<&'static str> {
    match protocol.to_ascii_lowercase().as_str() {
        "ftp" | "ftps" => vec!["resume", "find"],
        "local" => vec!["resume", "server_copy", "checksum"],
        "sftp" => vec!["resume", "find", "chmod", "symlinks", "permissions"],
        "scp" => vec!["resume", "find", "chmod", "symlinks", "permissions"],
        "webdav" => vec!["server_copy", "find"],
        "s3" => vec!["server_copy", "checksum"],
        "azure" => vec!["server_copy", "checksum"],
        "googledrive" | "googlephotos" => vec![
            "server_copy",
            "share_links",
            "versions",
            "change_tracking",
            "thumbnails",
        ],
        "dropbox" => vec![
            "server_copy",
            "share_links",
            "versions",
            "change_tracking",
            "thumbnails",
        ],
        "onedrive" => vec![
            "server_copy",
            "share_links",
            "versions",
            "change_tracking",
            "thumbnails",
        ],
        "box" => vec!["server_copy", "share_links", "versions"],
        // No versions: pCloud refuses `listrevisions` to an OAuth token.
        "pcloud" => vec!["server_copy", "share_links", "thumbnails"],
        // Thumbnails and versions only on the MEGAcmd backend; a new MEGA
        // connection opens the native API, which has neither.
        "mega" => vec!["server_copy", "share_links"],
        "proton" | "protondrive" => vec!["server_copy", "share_links"],
        "filen" => vec!["server_copy", "share_links"],
        "internxt" => vec!["share_links"],
        "kdrive" => vec!["server_copy", "share_links", "thumbnails"],
        "jottacloud" => vec!["server_copy", "share_links", "versions"],
        "zohoworkdrive" => vec!["server_copy", "share_links", "versions"],
        "yandexdisk" => vec!["server_copy", "share_links", "thumbnails"],
        "koofr" => vec!["server_copy", "share_links", "thumbnails"],
        "opendrive" => vec!["server_copy", "share_links"],
        "drime" => vec!["server_copy", "share_links"],
        "filelu" => vec!["share_links", "versions"],
        "fourshared" => vec!["share_links"],
        "swift" => vec!["server_copy", "checksum"],
        "immich" => vec!["thumbnails"],
        "twake" => vec!["server_copy", "checksum"],
        "dosya" => vec![
            "resume",
            "server_copy",
            "checksum",
            "find",
            "share_links",
            "versions",
        ],
        "github" | "gitlab" => vec!["share_links", "versions"],
        _ => vec![],
    }
}

pub fn provider_type_for_transfer_capabilities(protocol: &str) -> Option<ProviderType> {
    match protocol.to_ascii_lowercase().as_str() {
        "ftp" => Some(ProviderType::Ftp),
        "ftps" => Some(ProviderType::Ftps),
        "sftp" => Some(ProviderType::Sftp),
        "scp" => Some(ProviderType::Scp),
        "webdav" | "webdavs" | "web_dav" => Some(ProviderType::WebDav),
        "s3" => Some(ProviderType::S3),
        "aerocloud" | "aero_cloud" => Some(ProviderType::AeroCloud),
        "googledrive" | "google_drive" | "google drive" => Some(ProviderType::GoogleDrive),
        "googlephotos" | "google_photos" | "google photos" => Some(ProviderType::GooglePhotos),
        "dropbox" => Some(ProviderType::Dropbox),
        "onedrive" | "one_drive" | "one drive" => Some(ProviderType::OneDrive),
        "mega" => Some(ProviderType::Mega),
        "proton" | "protondrive" => Some(ProviderType::Proton),
        "box" => Some(ProviderType::Box),
        "pcloud" | "p_cloud" => Some(ProviderType::PCloud),
        "azure" => Some(ProviderType::Azure),
        "filen" => Some(ProviderType::Filen),
        "fourshared" | "four_shared" | "4shared" => Some(ProviderType::FourShared),
        "zohoworkdrive" | "zoho_workdrive" | "zoho workdrive" => Some(ProviderType::ZohoWorkdrive),
        "internxt" => Some(ProviderType::Internxt),
        "kdrive" | "k_drive" => Some(ProviderType::KDrive),
        "jottacloud" => Some(ProviderType::Jottacloud),
        "drime" | "drimecloud" | "drime_cloud" => Some(ProviderType::DrimeCloud),
        "filelu" | "file_lu" => Some(ProviderType::FileLu),
        "koofr" => Some(ProviderType::Koofr),
        "opendrive" | "open_drive" => Some(ProviderType::OpenDrive),
        "yandexdisk" | "yandex_disk" | "yandex disk" => Some(ProviderType::YandexDisk),
        "github" => Some(ProviderType::GitHub),
        "gitlab" => Some(ProviderType::GitLab),
        "swift" => Some(ProviderType::Swift),
        "immich" => Some(ProviderType::Immich),
        "twake" => Some(ProviderType::Twake),
        "imagekit" | "image_kit" => Some(ProviderType::ImageKit),
        "uploadcare" | "upload_care" => Some(ProviderType::Uploadcare),
        "backblaze" | "b2" | "backblazeb2" | "backblaze_b2" => Some(ProviderType::Backblaze),
        "cloudinary" => Some(ProviderType::Cloudinary),
        "dosya" => Some(ProviderType::Dosya),
        "local" => Some(ProviderType::Local),
        _ => None,
    }
}

/// Static provider-type transfer hints used when no live `StorageProvider`
/// instance is available (`agent-info`, MCP capabilities resource, profile
/// discovery). Values track the in-tree provider implementations so the
/// discovery matrix is capability-driven without requiring a session.
///
/// Endpoint-specific overrides (e.g. filen-s3 disabling multipart, SFTP/FTP
/// connection-spec pools) appear only under `source: "live_provider"`.
pub fn default_transfer_optimization_hints_for_provider(
    provider_type: ProviderType,
) -> TransferOptimizationHints {
    match provider_type {
        ProviderType::Sftp => TransferOptimizationHints {
            // Matches SftpProvider: range/delta/compression yes; resume flags
            // stay false on the provider-generic path (SCP upload workaround).
            supports_range_download: true,
            supports_compression: true,
            supports_delta_sync: true,
            supports_resume_download: false,
            supports_resume_upload: false,
            ..Default::default()
        },
        // Matches ScpProvider on a server with `dd`, `cat` and `head`: ranged
        // reads yes; resume flags false as for SFTP (it resumes through its
        // own methods); no delta.
        ProviderType::Scp => TransferOptimizationHints {
            supports_range_download: true,
            ..Default::default()
        },
        ProviderType::Ftp | ProviderType::Ftps => TransferOptimizationHints {
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_range_download: true,
            ..Default::default()
        },
        ProviderType::S3 => TransferOptimizationHints {
            // Mirrors S3Provider defaults (200 MiB threshold, 16 MiB parts).
            // Live filen-s3 endpoints flip multipart off after connect.
            supports_multipart: true,
            multipart_threshold: 200 * 1024 * 1024,
            multipart_part_size: 16 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_range_download: true,
            supports_resume_download: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("ETag".to_string()),
            ..Default::default()
        },
        ProviderType::Backblaze => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 200 * 1024 * 1024,
            multipart_part_size: 100 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_range_download: true,
            ..Default::default()
        },
        ProviderType::Azure => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 200 * 1024 * 1024,
            multipart_part_size: 8 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_range_download: true,
            supports_resume_download: true,
            ..Default::default()
        },
        ProviderType::WebDav => TransferOptimizationHints {
            supports_range_download: true,
            supports_resume_download: true,
            ..Default::default()
        },
        ProviderType::Koofr => TransferOptimizationHints {
            supports_range_download: true,
            supports_resume_download: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("koofr".to_string()),
            supports_delta_sync: true,
            ..Default::default()
        },
        ProviderType::Swift => TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        },
        ProviderType::Dropbox => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 150 * 1024 * 1024,
            multipart_part_size: 8 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::Box => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 20 * 1024 * 1024,
            multipart_part_size: 8 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("sha1".to_string()),
            ..Default::default()
        },
        ProviderType::GoogleDrive => TransferOptimizationHints {
            // Resumable session is sequential (max_parallel=1), not fan-out.
            supports_multipart: true,
            multipart_threshold: 5 * 1024 * 1024,
            multipart_part_size: 8 * 1024 * 1024,
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::OneDrive => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 4 * 1024 * 1024,
            multipart_part_size: 10 * 1024 * 1024,
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::PCloud => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 4 * 1024 * 1024,
            multipart_part_size: 4 * 1024 * 1024,
            multipart_max_parallel: 2,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::Filen => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 1024 * 1024,
            multipart_part_size: 1024 * 1024,
            multipart_max_parallel: 4,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::DrimeCloud => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 5 * 1024 * 1024,
            multipart_part_size: 5 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("etag".to_string()),
            ..Default::default()
        },
        ProviderType::YandexDisk => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 32 * 1024 * 1024,
            multipart_part_size: 8 * 1024 * 1024,
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::OpenDrive => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 5 * 1024 * 1024,
            multipart_part_size: 5 * 1024 * 1024,
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("md5".to_string()),
            ..Default::default()
        },
        ProviderType::Mega => TransferOptimizationHints {
            // Factory default is MegaNativeProvider (canonical chunk ramp).
            // A MEGAcmd-mode session reports its own hints under
            // `live_provider`: no resume in either direction.
            supports_multipart: true,
            multipart_threshold: 32 * 1024 * 1024,
            multipart_part_size: 1024 * 1024,
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        },
        ProviderType::Uploadcare => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 10 * 1024 * 1024,
            multipart_part_size: 5 * 1024 * 1024,
            multipart_max_parallel: 4,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_range_download: true,
            ..Default::default()
        },
        ProviderType::Cloudinary => TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: 100 * 1024 * 1024,
            multipart_part_size: 20 * 1024 * 1024,
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_range_download: true,
            ..Default::default()
        },
        ProviderType::KDrive => crate::providers::kdrive::kdrive_transfer_hints(),
        ProviderType::ImageKit => TransferOptimizationHints {
            supports_resume_download: true,
            supports_range_download: true,
            ..Default::default()
        },
        // Dosya splits an upload into the parts its server chooses, inside
        // the provider: the engine sees one whole-file upload. The digest is
        // the SHA-256 of a file sent in one request (none for parts).
        ProviderType::Dosya => TransferOptimizationHints {
            supports_resume_download: true,
            supports_range_download: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("sha256".to_string()),
            ..Default::default()
        },
        ProviderType::GooglePhotos
        | ProviderType::FileLu
        | ProviderType::FourShared
        | ProviderType::Internxt
        | ProviderType::Jottacloud
        | ProviderType::ZohoWorkdrive => TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        },
        // Intentionally conservative: single-shot / no transfer DAG fan-out.
        ProviderType::GitHub
        | ProviderType::GitLab
        | ProviderType::Immich
        | ProviderType::Twake
        | ProviderType::AeroCloud
        | ProviderType::Proton
        | ProviderType::AeroVaultMount
        | ProviderType::Peer
        | ProviderType::Mtp
        | ProviderType::Local => TransferOptimizationHints::default(),
    }
}

/// Providers whose `supports_server_side_copy()` is true in the implementation
/// independent of endpoint. Used so discovery does not depend only on the
/// coarser `protocol_features` token list (which omits aliases like `b2`).
fn provider_supports_server_side_copy_baseline(provider_type: ProviderType) -> bool {
    matches!(
        provider_type,
        ProviderType::S3
            | ProviderType::Azure
            | ProviderType::Backblaze
            | ProviderType::Swift
            | ProviderType::WebDav
            | ProviderType::Koofr
            | ProviderType::GoogleDrive
            | ProviderType::Dropbox
            | ProviderType::OneDrive
            | ProviderType::Box
            | ProviderType::PCloud
            | ProviderType::Mega
            | ProviderType::Filen
            | ProviderType::ZohoWorkdrive
            | ProviderType::KDrive
            | ProviderType::Jottacloud
            | ProviderType::DrimeCloud
            | ProviderType::FileLu
            | ProviderType::YandexDisk
            | ProviderType::OpenDrive
            | ProviderType::ImageKit
            | ProviderType::Twake
            | ProviderType::Dosya
    )
}

/// Static HttpClonePool baseline for providers whose executor kind does not
/// depend on a live connection_spec. Returns `(max_file_slots, max_list_slots)`.
///
/// SFTP/FTP pools are connection-spec gated and therefore **not** advertised
/// here; they upgrade under `live_provider` only.
fn static_http_clone_pool_slots(provider_type: ProviderType) -> Option<(u16, u16)> {
    match provider_type {
        ProviderType::S3 | ProviderType::Azure => Some((8, 8)),
        // B2: max(LARGE_FILE_MAX_PARALLEL=4, MULTI_THREAD_MAX_STREAMS=8) = 8;
        // list stays on locked single today.
        ProviderType::Backblaze => Some((8, 1)),
        // DAG-P1-05A: Drime + Uploadcare promote to HttpClonePool with ceiling 4;
        // list remains locked-single (no list_executor override).
        ProviderType::DrimeCloud | ProviderType::Uploadcare => Some((4, 1)),
        // Twake: clone workers share the client and the access token.
        ProviderType::Twake => Some((4, 1)),
        // Dosya: clone workers share the client and the path cache snapshot.
        ProviderType::Dosya => Some((4, 1)),
        // DAG-P1-05B: Dropbox + Box multipart part workers, ceiling 4;
        // list remains locked-single.
        ProviderType::Dropbox | ProviderType::Box => Some((4, 1)),
        // DAG-P1-05D: native Filen multipart part workers, ceiling 4;
        // list remains locked-single. Crypto/auth via Arc snapshot.
        ProviderType::Filen => Some((4, 1)),
        // Issue #591: vanilla WebDAV GET/PUT of distinct files is clone-safe
        // (HttpClonePool, ceiling 8). List stays locked-single.
        ProviderType::WebDav => Some((8, 1)),
        // DAG-P1-05C: pCloud deliberately stays off this registry because live
        // concurrent upload_write returns result 2068, so executor remains
        // LockedSingle (hints may still advertise multipart_max_parallel=2).
        _ => None,
    }
}

/// Human-readable semantics for the three capability `source` labels.
/// Embedded in `agent-info --json` so agents never confuse static registry
/// values with a live server probe.
pub fn capability_source_semantics() -> Value {
    json!({
        "protocol_defaults": {
            "meaning": "Provider-type baseline from the binary capability registry. No connection is opened.",
            "may_differ_from_live": true,
            "examples": [
                "filen-s3 endpoints disable multipart after connect",
                "SFTP/FTP connection-spec pools appear only under live_provider"
            ]
        },
        "profile_defaults": {
            "meaning": "Same registry as protocol_defaults, keyed by a saved profile's protocol string. No connection is opened.",
            "may_differ_from_live": true,
            "examples": [
                "providerId/endpoint quirks require agent-connect or a transfer path for live_provider"
            ]
        },
        "live_provider": {
            "meaning": "Capabilities taken from a connected StorageProvider instance (agent-connect or an active session).",
            "may_differ_from_live": false,
            "examples": [
                "endpoint-specific multipart disable",
                "SFTP/FTP pool when connection_spec is present"
            ]
        }
    })
}

pub fn transfer_capabilities_for_protocol(protocol: &str) -> Option<TransferCapabilities> {
    let provider_type = provider_type_for_transfer_capabilities(protocol)?;
    Some(transfer_capabilities_for_provider_type(
        provider_type,
        protocol,
    ))
}

pub fn transfer_capabilities_for_provider_type(
    provider_type: ProviderType,
    protocol_for_feature_hint: &str,
) -> TransferCapabilities {
    // A local folder's capabilities need no connection: the provider's own
    // value, not one derived from generic hints that would deny its resume.
    if provider_type == ProviderType::Local {
        return crate::providers::directory::DirectoryProvider::local_transfer_capabilities();
    }
    let server_copy = provider_supports_server_side_copy_baseline(provider_type)
        || capabilities_for_protocol(protocol_for_feature_hint).contains(&"server_copy");

    let mut caps = TransferCapabilities::from_provider_hints(
        provider_type,
        &default_transfer_optimization_hints_for_provider(provider_type),
        server_copy,
    );

    // Mirror StorageProvider::transfer_capabilities upgrades for providers
    // whose clone pool does not require a live connection_spec.
    if let Some((max_file, max_list)) = static_http_clone_pool_slots(provider_type) {
        caps.file_parallel = crate::transfer_dag::Capability::Supported;
        caps.session_pool = crate::transfer_dag::Capability::Supported;
        caps.max_file_slots = Some(max_file.max(1));
        if max_list > 1 {
            caps.list_parallel = crate::transfer_dag::Capability::Supported;
            caps.max_checker_slots = Some(max_list);
        }
    }

    caps
}

/// Build a transfer-capabilities discovery block.
///
/// `source` must be one of `protocol_defaults`, `profile_defaults`, or
/// `live_provider` (see [`capability_source_semantics`]). When
/// `live_capabilities` is `Some`, that value is used as-is and `source`
/// should be `"live_provider"`.
pub fn transfer_capabilities_block(
    protocol: &str,
    live_capabilities: Option<TransferCapabilities>,
    source: &str,
) -> Value {
    let is_live = live_capabilities.is_some();
    match live_capabilities.or_else(|| transfer_capabilities_for_protocol(protocol)) {
        Some(capabilities) => json!({
            "status": "ok",
            "source": source,
            "source_is_live": is_live,
            "capabilities": capabilities,
        }),
        None => json!({
            "status": "unsupported",
            "source": source,
            "source_is_live": is_live,
            "capabilities": TransferCapabilities::default(),
        }),
    }
}

/// Profile block: always present, summarises which profile the agent
/// is talking about. Never carries `status` (it's metadata, not a step
/// that can fail).
pub fn profile_block(profile: &ProfileSummary) -> Value {
    let mut obj = json!({
        "id": profile.id,
        "name": profile.name,
        "protocol": profile.protocol,
    });
    if !profile.host.is_empty() {
        obj["host"] = json!(profile.host);
    }
    if !profile.shown_username.is_empty() {
        obj["username"] = json!(profile.shown_username);
    }
    if let Some(p) = profile.port {
        obj["port"] = json!(p);
    }
    obj
}

pub fn path_block(profile: &ProfileSummary) -> Value {
    json!({
        "status": "ok",
        "value": profile.initial_path,
        "canonical": canonicalize_path(&profile.initial_path),
    })
}

pub fn capabilities_block(protocol: &str) -> Value {
    let features = capabilities_for_protocol(protocol);
    json!({
        "status": "ok",
        "features": features,
        "transfer_capabilities": transfer_capabilities_block(
            protocol,
            None,
            "protocol_defaults"
        ),
    })
}

/// Quota block builder. Some WebDAV servers return `total=0, used=0`
/// when their backend doesn't expose quota (e.g. Koofr's WebDAV, some
/// InfiniCloud configs); that shape is indistinguishable from "account
/// genuinely empty". Downgrade those to `unsupported` so agents don't
/// branch on misleading zeros: discovered via the 4-Sonnet
/// agent-friendliness audit (2026-04-26, Battery B).
pub fn quota_block_ok(used: u64, total: u64, available: u64) -> Value {
    if total == 0 && used == 0 {
        return json!({
            "status": "unsupported",
            "reason": "server_returned_zero_total",
        });
    }
    if total == 0 {
        // Used space without a limit (Swift, B2): the shape of
        // `aeroftp_storage_quota`.
        return json!({
            "status": "ok",
            "used_bytes": used,
            "total_bytes": null,
            "free_bytes": null,
        });
    }
    json!({
        "status": "ok",
        "used_bytes": used,
        "total_bytes": total,
        "free_bytes": available,
    })
}

pub fn quota_block_unsupported(protocol: &str) -> Value {
    json!({
        "status": "unsupported",
        "provider": protocol,
    })
}

/// `reason` can hold the words of the server, and a model reads them.
pub fn quota_block_unavailable(reason: &str) -> Value {
    json!({
        "status": "unavailable",
        "reason": crate::ai::safe_tool_error(reason),
    })
}

pub fn connect_block_ok(session_token: &str, elapsed_ms: u128) -> Value {
    json!({
        "status": "ok",
        "session_token": session_token,
        "elapsed_ms": elapsed_ms,
    })
}

/// `message` can hold the words of the server, and a model reads them.
pub fn connect_block_error(message: &str) -> Value {
    json!({
        "status": "error",
        "message": crate::ai::safe_tool_error(message),
    })
}

/// Protocol is outside agent-connect's live-connect allowlist (e.g.
/// pCloud, Filen, Koofr native, MEGA, Yandex) but the rest of the
/// payload: capabilities, path, profile metadata: is still useful.
/// Distinct status from `error` so agents can distinguish "we never
/// tried because protocol unsupported" from "we tried and it failed".
/// Maps to exit code 0 in the CLI (capabilities are still actionable).
pub fn connect_block_unsupported(protocol: &str) -> Value {
    json!({
        "status": "unsupported",
        "reason": format!(
            "Protocol '{protocol}' is not in agent-connect's live-connect allowlist. \
             capabilities/path/profile blocks are still valid; use protocol-specific commands to connect."
        ),
        "supported_protocols": LIVE_CONNECT_PROTOCOLS,
    })
}

/// The protocols `resolve_provider_type` connects, as the unsupported
/// payload names them (`webdavs` is an alias of `webdav`). One list, so the
/// payload cannot leave out a protocol the resolver accepts: it did for SCP.
const LIVE_CONNECT_PROTOCOLS: &[&str] = &[
    "ftp", "ftps", "sftp", "scp", "webdav", "s3", "github", "gitlab",
];

/// Build a top-level error payload for the case where profile lookup
/// itself failed (no profile block possible). Keeps the same shape as
/// successful payloads so agents don't need a separate error path.
pub fn lookup_error_payload(query: &str, err: &LookupError) -> Value {
    let kind = match err {
        LookupError::VaultClosed => "vault_closed",
        LookupError::ProfilesUnavailable(_) => "profiles_unavailable",
        LookupError::NotFound(_) => "not_found",
        LookupError::Ambiguous { .. } => "ambiguous",
    };
    let mut obj = json!({
        "query": query,
        "lookup": {
            "status": "error",
            "kind": kind,
            "message": err.to_string(),
        }
    });
    if let LookupError::Ambiguous { candidates, .. } = err {
        obj["lookup"]["candidates"] = json!(candidates);
    }
    obj
}

/// Map a profile's protocol string onto the small set of providers
/// `agent-connect` will actually drive. Returns `None` for protocols
/// outside the supported set (the caller surfaces that as
/// `connect.status = "unsupported"`).
fn resolve_provider_type(protocol: &str) -> Option<ProviderType> {
    match protocol.to_uppercase().as_str() {
        "FTP" => Some(ProviderType::Ftp),
        "FTPS" => Some(ProviderType::Ftps),
        "SFTP" => Some(ProviderType::Sftp),
        "SCP" => Some(ProviderType::Scp),
        "WEBDAV" | "WEBDAVS" => Some(ProviderType::WebDav),
        "S3" => Some(ProviderType::S3),
        "GITHUB" => Some(ProviderType::GitHub),
        "GITLAB" => Some(ProviderType::GitLab),
        _ => None,
    }
}

/// Outcome of attempting to bring a profile up to a live connection.
/// `Unsupported` is distinct from `Err` so the caller can populate the
/// `connect.status: "unsupported"` block (capabilities/path stay
/// valid) instead of the harsher `error` shape reserved for tried-and-
/// failed attempts.
enum ConnectOutcome {
    Connected(Box<dyn StorageProvider>),
    Unsupported,
    Err(String),
}

fn resolve_profile_password_for_user(
    store: &CredentialStore,
    user_id: Option<i64>,
    profile_id: &str,
) -> Result<String, String> {
    let key = format!("server_{profile_id}");
    // Owner-aware like the session-token path below: a secondary account
    // never falls back to the legacy owner's shared vault row; a captured
    // `None` reads the legacy keys only and fails closed if an account
    // appeared since the capture.
    let resolved = match user_id {
        Some(uid) => {
            crate::user_partitions::resolve_credential_for_user_owner_aware(store, uid, &key)
        }
        None => crate::user_partitions::resolve_legacy_only_credential_checked(store, &key),
    };
    Ok(resolved?.map(|s| s.to_string()).unwrap_or_default())
}

/// Attempt to instantiate + connect a provider for the given profile.
/// Reads the per-profile credential blob from the open vault.
async fn connect_provider(
    profile: &ProfileSummary,
    user_id: Option<i64>,
    no_scp_fallback: bool,
) -> ConnectOutcome {
    let Some(store) = CredentialStore::from_cache() else {
        return ConnectOutcome::Err("Vault not open".to_string());
    };
    // MUV-3: the user id is captured ONCE by the caller (with the profile
    // lookup) and passed to BOTH the password lookup and the session-token
    // lookup, so an intervening active-account switch cannot mix credentials
    // across accounts.
    let password = match resolve_profile_password_for_user(&store, user_id, &profile.id) {
        Ok(p) => p,
        Err(e) => return ConnectOutcome::Err(e),
    };

    let Some(provider_type) = resolve_provider_type(&profile.protocol) else {
        return ConnectOutcome::Unsupported;
    };

    let mut extra = extras_for_connect(profile, no_scp_fallback);

    // Azure stores its container under `options.bucket` in the desktop
    // schema (the UI shares the bucket field across S3/Azure), but the
    // provider expects it under `container`. Mirror what
    // `provider_commands::to_provider_config` does so agent-connect
    // doesn't fail with a "container required" error on profiles that
    // work fine in the GUI.
    if matches!(provider_type, ProviderType::Azure) {
        if let Some(bucket) = extra.remove("bucket") {
            extra.entry("container".to_string()).or_insert(bucket);
        }
    }
    if let Err(e) = crate::profile_loader::inject_vault_s3_session_token(
        provider_type,
        Some(&profile.id),
        profile.has_stored_session_token,
        &mut extra,
        |key| {
            // The captured account, not the active one: a `None` capture is a
            // legacy read and fails closed if an account activated since.
            crate::profile_loader::resolve_vault_s3_session_token_captured(&store, user_id, key)
        },
    ) {
        return ConnectOutcome::Err(e);
    }

    let config = ProviderConfig {
        name: profile.name.clone(),
        provider_type,
        host: profile.host.clone(),
        port: profile.port,
        username: if profile.username.is_empty() {
            None
        } else {
            Some(profile.username.clone())
        },
        password: if password.is_empty() {
            None
        } else {
            Some(password)
        },
        initial_path: Some(profile.initial_path.clone()),
        extra,
    };

    let mut provider = match ProviderFactory::create(&config) {
        Ok(p) => p,
        Err(e) => return ConnectOutcome::Err(format!("Failed to create provider: {e}")),
    };
    if let Err(e) = provider.connect().await {
        let clean = crate::providers::redact_secret_values(
            &e.to_string(),
            &crate::providers::config_secret_values(&config),
        );
        return ConnectOutcome::Err(format!("Connection failed: {clean}"));
    }
    ConnectOutcome::Connected(provider)
}

/// Build the full agent-connect payload for the CLI surface. Opens the
/// vault, locates the profile, attempts to connect, then collects
/// per-block status. Always returns a payload: failures surface as
/// `status: error` / `unavailable` on the offending block.
/// `no_scp_fallback` carries the CLI's `--no-scp-fallback`.
pub async fn build_agent_connect_payload_with(query: &str, no_scp_fallback: bool) -> Value {
    let store = match CredentialStore::from_cache() {
        Some(s) => s,
        None => return lookup_error_payload(query, &LookupError::VaultClosed),
    };
    // Capture the account ONCE: the profile lookup and the connect below must
    // read the same account, even if the active account switches in between.
    // A capture error is propagated, never collapsed to `None` (which would
    // read the legacy blob and could follow an account activated later).
    let user_id = match crate::user_partitions::cli_get_active_user(&store) {
        Ok(u) => u.map(|u| u.id),
        Err(e) => return lookup_error_payload(query, &LookupError::ProfilesUnavailable(e)),
    };
    let profile = match lookup_profile_for_user(&store, user_id, query) {
        Ok(p) => p,
        Err(e) => return lookup_error_payload(query, &e),
    };

    let path = path_block(&profile);
    let mut capabilities = capabilities_block(&profile.protocol);

    let connect_started = Instant::now();
    let connect_result = connect_provider(&profile, user_id, no_scp_fallback).await;
    let elapsed_ms = connect_started.elapsed().as_millis();

    let (connect, quota) = match connect_result {
        ConnectOutcome::Connected(mut provider) => {
            capabilities["transfer_capabilities"] = transfer_capabilities_block(
                &profile.protocol,
                Some(provider.transfer_capabilities()),
                "live_provider",
            );
            let connect = connect_block_ok(&profile.id, elapsed_ms);
            let quota = match provider.storage_info().await {
                Ok(info) => quota_block_ok(info.used, info.total, info.free),
                Err(ProviderError::NotSupported(_)) => quota_block_unsupported(&profile.protocol),
                Err(e) => quota_block_unavailable(&e.to_string()),
            };
            (connect, quota)
        }
        ConnectOutcome::Unsupported => {
            // Capabilities/path are still actionable for the agent -
            // they can choose protocol-specific commands. Quota is
            // marked unsupported (matches what FTP/S3 produce when the
            // protocol legitimately has no quota API).
            (
                connect_block_unsupported(&profile.protocol),
                quota_block_unsupported(&profile.protocol),
            )
        }
        ConnectOutcome::Err(msg) => (
            connect_block_error(&msg),
            quota_block_unavailable("connect failed"),
        ),
    };

    json!({
        "profile": profile_block(&profile),
        "connect": connect,
        "capabilities": capabilities,
        "quota": quota,
        "path": path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// pCloud refuses `listrevisions` to an OAuth token and a new MEGA
    /// connection opens the native API (no thumbnails, no versions): the
    /// capabilities an agent is told must not claim them.
    #[test]
    fn pcloud_and_mega_claim_no_capability_their_backend_refuses() {
        let pcloud = super::capabilities_for_protocol("pcloud");
        assert!(!pcloud.contains(&"versions"), "{pcloud:?}");
        let mega = super::capabilities_for_protocol("mega");
        assert!(!mega.contains(&"versions"), "{mega:?}");
        assert!(!mega.contains(&"thumbnails"), "{mega:?}");
    }

    #[test]
    fn canonicalize_collapses_slashes_and_strips_trailing() {
        assert_eq!(canonicalize_path(""), "/");
        assert_eq!(canonicalize_path("/"), "/");
        assert_eq!(canonicalize_path("//"), "/");
        assert_eq!(canonicalize_path("/foo"), "/foo");
        assert_eq!(canonicalize_path("/foo/"), "/foo");
        assert_eq!(canonicalize_path("/foo//bar"), "/foo/bar");
        assert_eq!(canonicalize_path("foo/bar"), "/foo/bar");
        assert_eq!(canonicalize_path("/foo/bar/"), "/foo/bar");
    }

    #[test]
    fn capabilities_known_protocols_have_features() {
        // Spot-check that the lookup table doesn't silently regress to
        // empty for the headline protocols.
        for proto in ["ftp", "sftp", "s3", "webdav", "googledrive", "dropbox"] {
            let feats = capabilities_for_protocol(proto);
            assert!(
                !feats.is_empty(),
                "{proto} should have at least one feature"
            );
        }
    }

    #[test]
    fn capabilities_is_case_insensitive() {
        assert_eq!(
            capabilities_for_protocol("S3"),
            capabilities_for_protocol("s3")
        );
        assert_eq!(
            capabilities_for_protocol("GoogleDrive"),
            capabilities_for_protocol("googledrive")
        );
    }

    #[test]
    fn capabilities_unknown_protocol_is_empty() {
        assert!(capabilities_for_protocol("xyzzy").is_empty());
    }

    /// An agent asking about SFTP without a connection learns that atomic
    /// rename is the server's answer, known after asking, instead of being
    /// told SFTP has none.
    #[test]
    fn transfer_capabilities_block_reports_sftp_atomic_rename_after_probe() {
        let v = transfer_capabilities_block("sftp", None, "protocol_defaults");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["capabilities"]["atomic_rename"], "supported_after_probe");
    }

    #[test]
    fn transfer_capabilities_block_exposes_parallel_limits() {
        let v = transfer_capabilities_block("backblaze", None, "profile_defaults");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["source"], "profile_defaults");
        assert_eq!(v["source_is_live"], false);
        assert_eq!(v["capabilities"]["multipart_upload"], "supported");
        assert_eq!(v["capabilities"]["max_chunk_slots"], 4);
        assert_eq!(v["capabilities"]["preferred_chunk_size"], 100 * 1024 * 1024);
        // B2 clone pool is static (no connection_spec gate).
        assert_eq!(v["capabilities"]["file_parallel"], "supported");
        assert_eq!(v["capabilities"]["session_pool"], "supported");
        assert_eq!(
            v["capabilities"]["strict_concurrent_range_download"],
            "supported"
        );
        assert_eq!(v["capabilities"]["server_side_copy"], "supported");
        assert_eq!(v["capabilities"]["max_file_slots"], 8);
    }

    #[test]
    fn transfer_capabilities_unknown_protocol_is_explicit() {
        let v = transfer_capabilities_block("xyzzy", None, "profile_defaults");
        assert_eq!(v["status"], "unsupported");
        assert_eq!(v["source"], "profile_defaults");
        assert_eq!(v["source_is_live"], false);
        assert_eq!(v["capabilities"]["max_file_slots"], 1);
    }

    #[test]
    fn capabilities_block_contains_transfer_capabilities() {
        let v = capabilities_block("sftp");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["transfer_capabilities"]["status"], "ok");
        assert_eq!(v["transfer_capabilities"]["source"], "protocol_defaults");
        assert_eq!(v["transfer_capabilities"]["source_is_live"], false);
        // SFTP pool is connection-spec gated: protocol_defaults stay single-lease.
        assert_eq!(
            v["transfer_capabilities"]["capabilities"]["strict_concurrent_range_download"],
            "unsupported"
        );
        assert_eq!(
            v["transfer_capabilities"]["capabilities"]["file_parallel"],
            "unsupported"
        );
        assert_eq!(
            v["transfer_capabilities"]["capabilities"]["session_pool"],
            "unsupported"
        );
    }

    #[test]
    fn s3_protocol_defaults_match_clone_pool_and_multipart() {
        let caps = transfer_capabilities_for_protocol("s3").expect("s3");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.strict_concurrent_range_download,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.server_side_copy,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(8));
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(caps.max_checker_slots, Some(8));
        assert_eq!(caps.preferred_chunk_size, Some(16 * 1024 * 1024));
        assert_eq!(caps.multipart_threshold, 200 * 1024 * 1024);
    }

    #[test]
    fn azure_protocol_defaults_advertise_multipart_and_pool() {
        let caps = transfer_capabilities_for_protocol("azure").expect("azure");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.strict_concurrent_range_download,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.server_side_copy,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(8));
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(caps.preferred_chunk_size, Some(8 * 1024 * 1024));
    }

    #[test]
    fn dropbox_protocol_defaults_advertise_clone_pool_ceiling_4() {
        // DAG-P1-05B: Dropbox concurrent-session part workers on HttpClonePool.
        let caps = transfer_capabilities_for_protocol("dropbox").expect("dropbox");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(4));
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
        assert_eq!(
            caps.server_side_copy,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.rate_limited_api,
            crate::transfer_dag::Capability::Supported
        );
    }

    #[test]
    fn filen_protocol_defaults_advertise_clone_pool_ceiling_4() {
        // DAG-P1-05D: native Filen multipart part workers on HttpClonePool.
        let caps = transfer_capabilities_for_protocol("filen").expect("filen");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(4));
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
        assert_eq!(
            caps.rate_limited_api,
            crate::transfer_dag::Capability::Supported
        );
    }

    #[test]
    fn pcloud_protocol_defaults_remain_locked_single_after_p1_05c() {
        // DAG-P1-05C: live concurrent upload_write → result 2068; retain LockedSingle.
        let caps = transfer_capabilities_for_protocol("pcloud").expect("pcloud");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_chunk_slots, Some(2));
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Unsupported
        );
        assert_eq!(caps.max_file_slots, Some(1));
        assert_eq!(
            caps.rate_limited_api,
            crate::transfer_dag::Capability::Supported
        );
    }

    #[test]
    fn box_protocol_defaults_advertise_clone_pool_ceiling_4() {
        // DAG-P1-05B: Box chunked-upload part workers on HttpClonePool.
        let caps = transfer_capabilities_for_protocol("box").expect("box");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(4));
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
    }

    #[test]
    fn drime_protocol_defaults_advertise_clone_pool_ceiling_4() {
        let caps = transfer_capabilities_for_protocol("drime").expect("drime");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(4));
        // List stays locked-single (no list_executor override).
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
    }

    #[test]
    fn webdav_protocol_defaults_advertise_clone_pool_ceiling_8() {
        // Issue #591: file-level WebDAV GET/PUT is HttpClonePool; list stays
        // locked. Multipart remains Nextcloud-only (vanilla threshold 0).
        let caps = transfer_capabilities_for_protocol("webdav").expect("webdav");
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(8));
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
        // Checker ceiling stays the from_provider_hints default (list is not pooled).
        assert_eq!(caps.max_checker_slots, Some(4));
        assert_eq!(
            caps.server_side_copy,
            crate::transfer_dag::Capability::Supported
        );
    }

    #[test]
    fn uploadcare_protocol_defaults_advertise_clone_pool_ceiling_4() {
        let caps = transfer_capabilities_for_protocol("uploadcare").expect("uploadcare");
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_chunk_slots, Some(4));
        assert_eq!(
            caps.file_parallel,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.session_pool,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(caps.max_file_slots, Some(4));
        assert_eq!(
            caps.list_parallel,
            crate::transfer_dag::Capability::Unsupported
        );
    }

    #[test]
    fn live_provider_source_flags_source_is_live() {
        let live = transfer_capabilities_for_protocol("s3").expect("s3");
        let v = transfer_capabilities_block("s3", Some(live), "live_provider");
        assert_eq!(v["source"], "live_provider");
        assert_eq!(v["source_is_live"], true);
        assert_eq!(v["status"], "ok");
    }

    #[test]
    fn capability_source_semantics_covers_all_labels() {
        let v = capability_source_semantics();
        for key in ["protocol_defaults", "profile_defaults", "live_provider"] {
            assert!(
                v[key]["meaning"].as_str().is_some_and(|s| !s.is_empty()),
                "missing semantics for {key}"
            );
        }
    }

    #[test]
    fn block_helpers_carry_status() {
        // Status is the agent's primary read: make sure each helper
        // sets it to the documented value.
        assert_eq!(connect_block_ok("srv_x", 100)["status"], "ok");
        assert_eq!(connect_block_error("boom")["status"], "error");
        assert_eq!(connect_block_unsupported("pcloud")["status"], "unsupported");
        assert_eq!(quota_block_ok(1, 100, 99)["status"], "ok");
        assert_eq!(quota_block_unsupported("ftp")["status"], "unsupported");
        assert_eq!(quota_block_unavailable("x")["status"], "unavailable");
    }

    #[test]
    fn a_refused_sign_in_leaves_the_words_of_the_server_out_of_the_blocks() {
        let refused = "Connection failed: 530 Login incorrect: FIXTUREWORD";
        for block in [
            connect_block_error(refused),
            quota_block_unavailable(refused),
        ] {
            let said = block.to_string();
            assert!(said.contains("refused the sign-in"), "{said}");
            assert!(!said.contains("FIXTUREWORD"), "{said}");
        }
        let other = "Connection failed: no route to host";
        assert_eq!(connect_block_error(other)["message"], other);
        assert_eq!(quota_block_unavailable(other)["reason"], other);
    }

    #[test]
    fn quota_block_ok_zero_total_downgrades_to_unsupported() {
        // Some WebDAV servers (Koofr, InfiniCloud variants) return 0/0
        // when their backend has no quota: surface as `unsupported`
        // so agents don't branch on misleading zeros. Caught by the
        // 4-Sonnet agent audit (Battery B, 2026-04-26).
        let v = quota_block_ok(0, 0, 0);
        assert_eq!(v["status"], "unsupported");
        assert_eq!(v["reason"], "server_returned_zero_total");
        assert!(
            v.get("used_bytes").is_none(),
            "should NOT carry zero counters"
        );
    }

    #[test]
    fn quota_block_ok_keeps_the_used_space_of_an_account_without_a_limit() {
        let v = quota_block_ok(10, 0, 0);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["used_bytes"], 10);
        assert!(v["total_bytes"].is_null() && v["free_bytes"].is_null());
    }

    #[test]
    fn quota_block_ok_nonzero_total_stays_ok() {
        let v = quota_block_ok(10, 100, 90);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["used_bytes"], 10);
        assert_eq!(v["total_bytes"], 100);
        assert_eq!(v["free_bytes"], 90);
    }

    #[test]
    fn connect_block_unsupported_lists_supported_protocols() {
        let v = connect_block_unsupported("pcloud");
        assert_eq!(v["status"], "unsupported");
        let supported = v["supported_protocols"].as_array().unwrap();
        for proto in [
            "ftp", "ftps", "sftp", "scp", "webdav", "s3", "github", "gitlab",
        ] {
            assert!(
                supported.iter().any(|x| x == proto),
                "supported_protocols must include {proto}"
            );
        }
    }

    #[test]
    fn the_unsupported_payload_names_exactly_the_protocols_the_resolver_connects() {
        for proto in LIVE_CONNECT_PROTOCOLS {
            assert!(
                resolve_provider_type(proto).is_some(),
                "{proto} is listed but not connected"
            );
        }
        // Every protocol name a profile can carry, through the resolver.
        for proto in [
            "ftp",
            "ftps",
            "sftp",
            "scp",
            "webdav",
            "s3",
            "github",
            "gitlab",
            "googledrive",
            "dropbox",
            "onedrive",
            "mega",
            "box",
            "pcloud",
            "azure",
            "filen",
            "koofr",
            "jottacloud",
            "swift",
            "opendrive",
            "proton",
            "mtp",
            "local",
        ] {
            if resolve_provider_type(proto).is_some() {
                assert!(
                    LIVE_CONNECT_PROTOCOLS.contains(&proto),
                    "{proto} is connected but not listed"
                );
            }
        }
    }

    #[test]
    fn lookup_error_payload_carries_kind() {
        let err = LookupError::NotFound("ghost".to_string());
        let payload = lookup_error_payload("ghost", &err);
        assert_eq!(payload["lookup"]["status"], "error");
        assert_eq!(payload["lookup"]["kind"], "not_found");
        assert_eq!(payload["query"], "ghost");
    }

    #[test]
    fn flatten_options_uses_canonical_aliases() {
        let v = json!({
            "webdavScheme": "https",
            "allowCleartextStorage": true,
            "pcloudRegion": "eu",
            "privateKeyPath": "/tmp/id",
            "trustUnknownHosts": false,
            "sseKmsKeyId": "kms-1",
        });
        let m = flatten_options(Some(&v));
        assert_eq!(m.get("tls_mode"), Some(&"https".to_string()));
        assert_eq!(
            m.get("allow_cleartext_storage_endpoint"),
            Some(&"true".to_string())
        );
        assert_eq!(m.get("region"), Some(&"eu".to_string()));
        assert_eq!(m.get("private_key_path"), Some(&"/tmp/id".to_string()));
        assert_eq!(m.get("trust_unknown_hosts"), Some(&"false".to_string()));
        assert_eq!(m.get("sse_kms_key_id"), Some(&"kms-1".to_string()));
        assert!(!m.contains_key("webdav_scheme"));
        assert!(!m.contains_key("allow_cleartext_storage"));
        assert!(!m.contains_key("pcloud_region"));
    }

    /// Both inline token spellings canonicalize to `session_token`, so map
    /// iteration order must not decide the winner: a blank `sessionToken`
    /// must not clobber a usable `session_token` (and a usable camelCase must
    /// win over a snake_case one), matching the shared selector every other
    /// surface uses.
    #[test]
    fn flatten_options_resolves_the_inline_token_pair_deterministically() {
        let blank_camel_usable_snake = json!({
            "sessionToken": "   ",
            "session_token": "tok-snake",
        });
        let m = flatten_options(Some(&blank_camel_usable_snake));
        assert_eq!(
            m.get("session_token").map(String::as_str),
            Some("tok-snake"),
            "a blank camelCase must fall back to the usable snake_case: {m:?}"
        );

        let usable_camel = json!({
            "sessionToken": "tok-camel",
            "session_token": "tok-snake",
        });
        let m = flatten_options(Some(&usable_camel));
        assert_eq!(
            m.get("session_token").map(String::as_str),
            Some("tok-camel"),
            "a usable camelCase wins over snake_case: {m:?}"
        );

        let both_blank = json!({ "sessionToken": "", "session_token": "  " });
        let m = flatten_options(Some(&both_blank));
        assert!(
            m.get("session_token").is_none_or(|s| s.trim().is_empty()),
            "two blank spellings yield no usable token: {m:?}"
        );
    }

    #[test]
    fn flatten_options_skips_complex_values() {
        let v = json!({
            "bucket": "my-bucket",
            "verifyCert": false,
            "port": 9000,
            "tlsMode": "implicit",
            "ignoredArr": [1, 2],
            "ignoredObj": {"k": "v"},
            "ignoredNull": null,
        });
        let m = flatten_options(Some(&v));
        assert_eq!(m.get("bucket"), Some(&"my-bucket".to_string()));
        assert_eq!(m.get("verify_cert"), Some(&"false".to_string()));
        assert_eq!(m.get("port"), Some(&"9000".to_string()));
        assert_eq!(m.get("tls_mode"), Some(&"implicit".to_string()));
        assert!(!m.contains_key("ignored_arr"));
        assert!(!m.contains_key("ignored_obj"));
        assert!(!m.contains_key("ignored_null"));
    }

    /// The agent opens the folder the CLI, the MCP pool and the GUI open: a
    /// hosted Nextcloud root saved by an older preset and an old-preset
    /// Jianguoyun `/dav` are the root, a bound Jianguoyun profile keeps its
    /// folder, `{username}` is filled, and no start folder is the root.
    #[test]
    fn an_agent_profile_opens_the_start_folder_the_cli_opens() {
        let start = |profile: serde_json::Value| profile_summary_from(&profile).initial_path;
        let jianguoyun = serde_json::json!({
            "id": "j", "name": "j", "protocol": "webdav", "providerId": "jianguoyun",
            "host": "https://dav.jianguoyun.com/dav", "initialPath": "/dav/"
        });
        assert_eq!(start(jianguoyun.clone()), "/");
        let mut bound = jianguoyun;
        bound["aeroCryptOverlay"] = serde_json::json!({ "enabled": true });
        assert_eq!(start(bound), "/dav/");
        assert_eq!(
            start(serde_json::json!({
                "id": "m", "name": "m", "protocol": "webdav", "providerId": "murena",
                "username": "alice", "initialPath": "/remote.php/dav/files/{username}/"
            })),
            "/"
        );
        assert_eq!(
            start(serde_json::json!({
                "id": "s", "name": "s", "protocol": "sftp", "username": "alice",
                "initialPath": "/home/{username}/docs"
            })),
            "/home/alice/docs"
        );
        assert_eq!(
            start(serde_json::json!({ "id": "n", "name": "n", "protocol": "sftp" })),
            "/"
        );
    }

    /// The agent path gives a saved FTP profile with no TLS mode the GUI's
    /// default too (#1506 Requested 198), and FTPS keeps its implicit one.
    #[test]
    fn an_agent_profile_without_a_tls_mode_requires_tls() {
        let ftp = profile_summary_from(&serde_json::json!({
            "id": "srv_a", "name": "a", "protocol": "ftp", "host": "ftp.example.com"
        }));
        assert_eq!(
            ftp.extras.get("tls_mode").map(String::as_str),
            Some("explicit")
        );
        let ftps = profile_summary_from(&serde_json::json!({
            "id": "srv_b", "name": "b", "protocol": "ftps", "host": "ftp.example.com"
        }));
        assert_eq!(
            ftps.extras.get("tls_mode").map(String::as_str),
            Some("implicit")
        );
        let plain = profile_summary_from(&serde_json::json!({
            "id": "srv_c", "name": "c", "protocol": "ftp", "host": "ftp.example.com",
            "options": {"tlsMode": "none"}
        }));
        assert_eq!(
            plain.extras.get("tls_mode").map(String::as_str),
            Some("none")
        );
    }

    #[test]
    fn flatten_options_handles_missing_blob() {
        assert!(flatten_options(None).is_empty());
        assert!(flatten_options(Some(&Value::Null)).is_empty());
    }

    #[test]
    fn flatten_options_drops_options_borne_profile_id() {
        let v = json!({
            "profile_id": "srv_attacker",
            "profileId": "srv_attacker_camel",
            "bucket": "ok",
        });
        let m = flatten_options(Some(&v));
        assert!(!m.contains_key("profile_id"));
        assert_eq!(m.get("bucket"), Some(&"ok".to_string()));
    }

    /// The connect answer names the profile to a model or an MCP client: a
    /// Telnyx key saved as the user name, the address only in the endpoint
    /// option, is shown as its label, while the connection keeps the key.
    #[test]
    fn the_connect_answer_never_shows_a_telnyx_key() {
        let saved = [serde_json::json!({
            "id": "t", "name": "telnyx", "protocol": "s3", "host": "",
            "providerId": "custom-s3", "username": "KEY123",
            "options": {"endpoint": "https://us-central-1.telnyxcloudstorage.com"}
        })];
        let profile = lookup_profile_in(&saved, "telnyx").unwrap();
        assert_eq!(profile.username, "KEY123", "what the connection signs with");
        let shown = profile_block(&profile);
        assert_eq!(
            shown["username"],
            serde_json::json!(crate::bridge_shared::telnyx_profile_label("KEY123"))
        );
        assert!(!shown.to_string().contains("KEY123"), "{shown}");
    }

    #[test]
    fn extras_for_connect_overwrites_options_borne_profile_id() {
        let profile = ProfileSummary {
            id: "srv_real".to_string(),
            name: "real".to_string(),
            protocol: "jottacloud".to_string(),
            host: String::new(),
            username: String::new(),
            shown_username: String::new(),
            port: None,
            initial_path: "/".to_string(),
            has_stored_session_token: false,
            extras: HashMap::from([("profile_id".to_string(), "srv_attacker".to_string())]),
        };
        let extra = extras_for_connect(&profile, false);
        assert_eq!(
            extra.get("profile_id").map(String::as_str),
            Some("srv_real")
        );
    }

    #[test]
    fn no_scp_fallback_turns_the_fallback_off_for_agent_connect() {
        let profile = ProfileSummary {
            id: "srv_1".to_string(),
            name: "router".to_string(),
            protocol: "sftp".to_string(),
            host: "192.0.2.1".to_string(),
            username: "root".to_string(),
            shown_username: "root".to_string(),
            port: None,
            initial_path: "/".to_string(),
            has_stored_session_token: false,
            extras: HashMap::from([("allow_scp_fallback".to_string(), "true".to_string())]),
        };
        assert_eq!(
            extras_for_connect(&profile, true)
                .get("allow_scp_fallback")
                .map(String::as_str),
            Some("false")
        );
        assert_eq!(
            extras_for_connect(&profile, false)
                .get("allow_scp_fallback")
                .map(String::as_str),
            Some("true"),
            "without the flag the profile's own choice stands"
        );

        // A profile that never set the option, the default, gets it too.
        let default = ProfileSummary {
            extras: HashMap::new(),
            ..profile
        };
        assert_eq!(
            extras_for_connect(&default, true)
                .get("allow_scp_fallback")
                .map(String::as_str),
            Some("false")
        );
        assert!(!extras_for_connect(&default, false).contains_key("allow_scp_fallback"));
    }

    #[test]
    fn ambiguous_lookup_includes_candidates() {
        let err = LookupError::Ambiguous {
            query: "prod".to_string(),
            candidates: vec!["prod-a".to_string(), "prod-b".to_string()],
        };
        let payload = lookup_error_payload("prod", &err);
        assert_eq!(payload["lookup"]["kind"], "ambiguous");
        assert_eq!(payload["lookup"]["candidates"], json!(["prod-a", "prod-b"]));
    }

    #[test]
    fn connect_provider_reads_password_and_session_token_from_captured_user_across_switch() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "agent_session::tests::connect_provider_reads_password_and_session_token_from_captured_user_across_switch",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let xdg = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", xdg.path());
        std::env::set_var("AEROFTP_MASTER_PASSWORD", "synthetic test master");
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");

        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic test master").unwrap();
        CredentialStore::unlock_with_master("synthetic test master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        let user_a =
            crate::user_partitions::create_user(&mut conn, &root_key, "Alice", None, None, None)
                .unwrap();
        let user_b =
            crate::user_partitions::create_user(&mut conn, &root_key, "Bob", None, None, None)
                .unwrap();
        crate::user_partitions::set_active_user(&conn, user_a.id).unwrap();
        drop(conn);

        let pid = "srv_switch_test";
        crate::user_partitions::store_credential_for_user_dual(
            &store,
            user_a.id,
            &format!("server_{pid}"),
            "ALICE-SECRET",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user_typed_dual(
            &store,
            user_a.id,
            &crate::profile_loader::aws_session_token_vault_key(pid),
            "aws_session_token",
            "ALICE-TOKEN",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user_dual(
            &store,
            user_b.id,
            &format!("server_{pid}"),
            "BOB-SECRET",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user_typed_dual(
            &store,
            user_b.id,
            &crate::profile_loader::aws_session_token_vault_key(pid),
            "aws_session_token",
            "BOB-TOKEN",
        )
        .unwrap();

        // Capture Alice's user_id, then switch active user to Bob BEFORE the
        // password and session-token reads run. Both must come from Alice.
        let captured = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .map(|u| u.id);
        assert_eq!(captured, Some(user_a.id));

        let conn = crate::user_partitions::open_or_init_cli().unwrap();
        crate::user_partitions::set_active_user(&conn, user_b.id).unwrap();
        drop(conn);

        let pw = resolve_profile_password_for_user(&store, captured, pid).unwrap();
        let mut extra = HashMap::new();
        crate::profile_loader::inject_vault_s3_session_token(
            ProviderType::S3,
            Some(pid),
            true,
            &mut extra,
            |key| {
                crate::profile_loader::resolve_vault_s3_session_token_owner_aware(
                    &store, captured, key,
                )
            },
        )
        .unwrap();

        assert_eq!(pw, "ALICE-SECRET");
        assert_eq!(
            extra.get("session_token").map(String::as_str),
            Some("ALICE-TOKEN")
        );
    }

    /// A session-token read captured with NO account (legacy) reads the legacy
    /// vault key only, and fails closed with ACCOUNT_CHANGED when an account
    /// has activated since the capture: the new account's partition token
    /// must never be served to a caller that captured `None`. The no-switch
    /// control reads the legacy key successfully.
    #[test]
    fn a_legacy_captured_token_read_fails_closed_when_an_account_activates() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "agent_session::tests::a_legacy_captured_token_read_fails_closed_when_an_account_activates",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let xdg = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", xdg.path());
        std::env::set_var("AEROFTP_MASTER_PASSWORD", "synthetic test master");
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");

        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic test master").unwrap();
        CredentialStore::unlock_with_master("synthetic test master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let key = crate::profile_loader::aws_session_token_vault_key("srv-legacy");
        store.store(&key, "LEGACY-TOKEN").unwrap();

        // Control: no active account at read time -> the legacy vault key.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute(
                "UPDATE global_state SET value = '' WHERE key = 'active_user_id'",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            crate::profile_loader::resolve_vault_s3_session_token_captured(&store, None, &key)
                .unwrap()
                .as_deref(),
            Some("LEGACY-TOKEN"),
            "a no-switch legacy read returns the legacy vault token"
        );

        // An account activates after the capture: the same read must fail
        // closed and must not serve that account's partition token.
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        let bob =
            crate::user_partitions::create_user(&mut conn, &root_key, "Bob", None, None, None)
                .unwrap();
        crate::user_partitions::set_active_user(&conn, bob.id).unwrap();
        drop(conn);
        crate::user_partitions::store_credential_for_user_typed_dual(
            &store,
            bob.id,
            &key,
            "aws_session_token",
            "BOB-TOKEN",
        )
        .unwrap();
        let err =
            crate::profile_loader::resolve_vault_s3_session_token_captured(&store, None, &key)
                .expect_err(
                    "a legacy-captured token read must fail closed once an account is active",
                );
        assert_eq!(err, crate::user_partitions::ACCOUNT_CHANGED, "{err}");

        CredentialStore::clear_cache();
    }

    /// R15 pin: a lookup bound to one account reads that account's partition,
    /// not the legacy blob (which is only re-mirrored on profile writes, so it
    /// goes stale on an account switch); and the password read for a secondary
    /// account never falls back to the legacy owner's shared vault row.
    #[test]
    fn a_lookup_and_password_read_bound_to_an_account_stay_in_that_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "agent_session::tests::a_lookup_and_password_read_bound_to_an_account_stay_in_that_account",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let xdg = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", xdg.path());
        std::env::set_var("AEROFTP_MASTER_PASSWORD", "synthetic test master");
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");

        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic test master").unwrap();
        CredentialStore::unlock_with_master("synthetic test master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();

        // The legacy blob holds a stale list; the first account's partition
        // holds its own profile with the same lookup name.
        store
            .store(
                "config_server_profiles",
                &json!([{"id": "srv-stale", "name": "lab", "protocol": "sftp",
                    "host": "stale.example", "port": 22, "username": "stale"}])
                .to_string(),
            )
            .unwrap();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root_key,
            first,
            &[json!({"id": "srv-a", "name": "lab", "protocol": "sftp",
                "host": "a.example", "port": 22, "username": "u"})],
        )
        .unwrap();
        drop(conn);

        // Bound to the first account: its partition answers, with its host.
        let found = lookup_profile_for_user(&store, Some(first), "lab").unwrap();
        assert_eq!(found.id, "srv-a");
        assert_eq!(found.host, "a.example");

        // Switch to the second account: a lookup bound to it must NOT find the
        // stale blob's profile (the old code read the blob and returned
        // srv-stale, the previous account's profile, under the new account).
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, second).unwrap();
        }
        assert!(
            lookup_profile_for_user(&store, Some(second), "lab").is_err(),
            "a lookup bound to the second account must not answer from the stale legacy blob"
        );

        // The password leg: the legacy owner's shared vault row answers only
        // for the legacy owner, never for the secondary account.
        store.store("server_srv-a", "LEGACY-OWNER-PW").unwrap();
        assert_eq!(
            resolve_profile_password_for_user(&store, Some(first), "srv-a").unwrap(),
            "LEGACY-OWNER-PW",
            "the legacy owner still gets the shared fallback"
        );
        assert_eq!(
            resolve_profile_password_for_user(&store, Some(second), "srv-a").unwrap(),
            "",
            "a secondary account must not receive the legacy owner's password"
        );

        CredentialStore::clear_cache();
    }

    /// A server can write a password in its refusal. The two connections to a
    /// saved server of the agents, each on its own path, must not repeat it.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_server_that_repeats_the_password_does_not_make_the_agent_repeat_it() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "agent_session::tests::a_server_that_repeats_the_password_does_not_make_the_agent_repeat_it",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let xdg = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", xdg.path());
        std::env::set_var("AEROFTP_MASTER_PASSWORD", "synthetic test master");
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");

        // S3 reports the message of a refusal, and takes out of it only the
        // secrets it sends: the secret key is not one of them.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let body = "<Error><Code>AccessDenied</Code>\
                        <Message>no entry with FIXTURE-PW-9911</Message></Error>";
            let reply = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/xml\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.is_empty() {
                        let _ = write.write_all(reply.as_bytes()).await;
                        break;
                    }
                }
            }
        });

        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic test master").unwrap();
        CredentialStore::unlock_with_master("synthetic test master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let user = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root_key,
            user,
            &[json!({"id": "srv-echo", "name": "lab", "protocol": "s3",
                "host": "127.0.0.1", "port": port, "username": "u",
                "options": {"bucket": "b", "endpoint": format!("http://127.0.0.1:{port}")}})],
        )
        .unwrap();
        drop(conn);
        store.store("server_srv-echo", "FIXTURE-PW-9911").unwrap();

        let profile = lookup_profile_for_user(&store, Some(user), "lab").unwrap();
        let connected = connect_provider(&profile, Some(user), true).await;
        let ConnectOutcome::Err(of_session) = connected else {
            panic!("the fake server refuses the sign-in");
        };
        let saved: crate::ai_tools::SavedServerInfo = serde_json::from_value(json!({
            "id": "srv-echo", "name": "lab", "host": "127.0.0.1", "port": port,
            "username": "u", "protocol": "s3"
        }))
        .unwrap();
        let of_tool = crate::ai_tools::create_temp_provider_expecting(&saved, None)
            .await
            .err()
            .expect("the fake server refuses the sign-in");
        server.abort();
        for error in [of_session, of_tool] {
            assert!(error.contains("no entry with [REDACTED]"), "{error}");
            assert!(!error.contains("FIXTURE-PW-9911"), "{error}");
        }

        CredentialStore::clear_cache();
    }

    /// A lookup that captured NO active account reads the legacy blob only:
    /// an account activated AFTER the capture must not leak its partition into
    /// the lookup (the captured `None` is mapped to `LEGACY_ONLY_ACCOUNT`, it
    /// is not re-resolved against the active account at call time). The
    /// no-switch control reads the legacy blob successfully first.
    #[test]
    fn a_captured_no_account_lookup_never_follows_an_account_activated_later() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "agent_session::tests::a_captured_no_account_lookup_never_follows_an_account_activated_later",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let xdg = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", xdg.path());
        std::env::set_var("AEROFTP_MASTER_PASSWORD", "synthetic test master");
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");

        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic test master").unwrap();
        CredentialStore::unlock_with_master("synthetic test master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();

        // The legacy scope holds one profile under the lookup name "lab":
        // the legacy owner's partition row, with the vault blob kept as its
        // mirror carrying a decoy so a raw-blob read would answer wrongly.
        store
            .store(
                "config_server_profiles",
                &json!([{"id": "srv-stale", "name": "lab", "protocol": "sftp",
                    "host": "stale.example", "port": 22, "username": "u"}])
                .to_string(),
            )
            .unwrap();
        let owner;
        {
            let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
            owner = crate::user_partitions::get_active_user(&conn)
                .unwrap()
                .expect("the default account")
                .id;
            let root_key = store.derive_user_partition_wrapping_key();
            crate::user_partitions::replace_server_profiles_for(
                &mut conn,
                &root_key,
                owner,
                &[
                    json!({"id": "srv-legacy", "name": "lab", "protocol": "sftp",
                    "host": "legacy.example", "port": 22, "username": "u"}),
                ],
            )
            .unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        }
        let captured = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .map(|u| u.id);
        assert_eq!(captured, None, "precondition: no active account at capture");

        // No-switch control: the captured None reads the legacy owner's list.
        let found = lookup_profile_for_user(&store, captured, "lab").unwrap();
        assert_eq!(found.id, "srv-legacy");
        assert_eq!(found.host, "legacy.example");

        // Activate an account whose partition holds a DIFFERENT profile under
        // the same lookup name.
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root_key,
            second,
            &[json!({"id": "srv-b", "name": "lab", "protocol": "sftp",
                "host": "b.example", "port": 22, "username": "u"})],
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, second).unwrap();
        drop(conn);

        // The SAME captured None must still answer from the legacy owner's
        // list, never from the account activated after the capture.
        let found = lookup_profile_for_user(&store, captured, "lab").unwrap();
        assert_eq!(
            found.id, "srv-legacy",
            "a captured no-account lookup must not follow an account activated after the capture"
        );
        assert_eq!(found.host, "legacy.example");

        CredentialStore::clear_cache();
    }
}
