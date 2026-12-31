//! CredentialProvider trait: abstracts credential/vault access
//!
//! Tauri implementation reads from vault.db (AES-256-GCM + Argon2id).
//! CLI implementation reads from vault cache (if open) or env vars
//! (AEROFTP_HOST / AEROFTP_USER / AEROFTP_PASS).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/// Server profile metadata (no secrets).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServerProfile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    /// The name to show ([`crate::bridge_shared::shown_profile_username`]),
    /// not always the saved one: a Telnyx profile can hold its API key there,
    /// and this record reaches a model, an MCP client and the approval keys.
    /// The label shown instead is distinct per key, so the connection
    /// identity still tells two accounts apart. A connection reads the login
    /// from the saved profile, never from here.
    pub username: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// G27: the crypt-overlay lane this profile is bound to (`aerocrypt` or
    /// `rclone-crypt`), or `None` when it carries no enabled binding. Carried
    /// on the profile rather than recomputed by each surface, because the
    /// binding is dropped on the way here: `mcp::load_safe_profiles` reduces a
    /// profile to a handful of keys, so a surface downstream of it has nothing
    /// left to derive from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crypt_overlay: Option<String>,
    /// The profile-aware protocol class (`Crypt` for a bound profile, otherwise
    /// the transport family). Empty when it was not derived.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protocol_class: String,
    /// Where the profile's sign-in lives
    /// ([`crate::profile_auth_state::profile_auth_source`]): derived here for
    /// the same reason as `crypt_overlay`, since the options it reads do not
    /// survive `mcp::load_safe_profiles`.
    #[serde(default = "default_auth_source", skip_serializing)]
    pub auth_source: crate::profile_auth_state::AuthSource,
    /// The profile's non-secret provider options (bucket, region, endpoint,
    /// container, ...) as one digest ([`profile_destination`]): they choose
    /// where a connection lands as much as the host does. Derived, and
    /// carried by `mcp::load_safe_profiles` as a digest, never the values.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub destination: String,
    /// The folder a connection to the profile opens at
    /// ([`crate::profile_loader::profile_start_folder`]), which a stored
    /// answer the written `initial_path` does not show can move (the
    /// Jianguoyun `dav` folder). Derived, and carried by
    /// `mcp::load_safe_profiles`, which drops that answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_folder: String,
}

fn default_auth_source() -> crate::profile_auth_state::AuthSource {
    crate::profile_auth_state::AuthSource::Vault
}

impl ServerProfile {
    /// What the profile connects to, and nothing that only names or labels
    /// it: an approval is bound to this as well as to the id, because a
    /// profile edited to another host keeps its id.
    ///
    /// A field the saved profile leaves out counts as the default the listed
    /// record writes in its place (`mcp::safe_profile_record`): approved from
    /// the list, the profile was refused as changed when it was opened.
    pub fn connection_identity(&self) -> String {
        let protocol = match self.protocol.as_str() {
            "" => "ftp",
            protocol => protocol,
        };
        serde_json::json!([
            protocol,
            self.host,
            self.port,
            self.username,
            self.initial_path.as_deref().unwrap_or("/"),
            self.provider_id.as_deref().unwrap_or(""),
            self.crypt_overlay,
            self.destination,
            self.start_folder,
        ])
        .to_string()
    }

    /// The one place a saved profile's JSON becomes a [`ServerProfile`].
    ///
    /// G27: the Tauri, CLI and MCP providers each built this record by hand
    /// from the same JSON, which is how the two crypt fields came to exist on
    /// one surface and not the others. The defaults are declared here rather
    /// than repeated: a profile with no `id` is not a profile (hence `None`),
    /// and the rest fall back to the values all three already used — empty
    /// strings, port 0, and `ftp` as the protocol.
    ///
    /// Reading a profile that has already been through
    /// `mcp::load_safe_profiles` is lossless for these fields, because that
    /// function now carries the two derived values forward.
    pub fn from_profile_json(p: &serde_json::Value) -> Option<Self> {
        let str_or = |key: &str, fallback: &str| -> String {
            p.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or(fallback)
                .to_string()
        };
        // A profile that arrives pre-derived (via `load_safe_profiles`) keeps
        // its answer; a raw one is classified here. Both routes run the same
        // library rule, so the two can never disagree.
        let crypt_overlay = match p.get("cryptOverlay") {
            Some(v) => v.as_str().map(String::from),
            None => crate::crypt_overlay_provider::profile_crypt_overlay_kind(p).map(String::from),
        };
        let protocol_class = p
            .get("protocolClass")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                crate::crypt_overlay_provider::profile_protocol_class(p).to_string()
            });

        let auth_source = p
            .get("authSource")
            .and_then(|v| v.as_str())
            .and_then(crate::profile_auth_state::AuthSource::parse)
            .unwrap_or_else(|| crate::profile_auth_state::profile_auth_source(p));

        Some(Self {
            id: p.get("id")?.as_str()?.to_string(),
            name: str_or("name", ""),
            // The address the connection really opens (`host` or the `server`
            // fallback), never `host` alone: an edit to `server` on a profile
            // with an empty `host` must invalidate an approved target.
            host: crate::profile_loader::profile_server_address(p).to_string(),
            port: p.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16,
            username: crate::bridge_shared::shown_profile_username(p),
            protocol: str_or("protocol", "ftp"),
            initial_path: p
                .get("initialPath")
                .and_then(|v| v.as_str())
                .map(String::from),
            provider_id: p
                .get("providerId")
                .and_then(|v| v.as_str())
                .map(String::from),
            crypt_overlay,
            protocol_class,
            auth_source,
            // Pre-derived on a safe record, computed on a raw profile.
            destination: p
                .get("destination")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| profile_destination(p)),
            // Always derived: a saved or imported profile never chooses it.
            start_folder: crate::profile_loader::profile_start_folder(p),
        })
    }

    /// A [`ServerProfile`] from a record `mcp::safe_profile_record` made:
    /// that record drops the fields the start folder is derived from and
    /// carries the derived value as `startFolder`, read here and only here.
    pub fn from_safe_record(p: &serde_json::Value) -> Option<Self> {
        let mut profile = Self::from_profile_json(p)?;
        if let Some(start) = p.get("startFolder").and_then(|v| v.as_str()) {
            profile.start_folder = start.to_string();
        }
        Some(profile)
    }
}

/// A digest of the provider options a saved profile connects with, its
/// secrets left out: an S3 profile edited to another bucket or region keeps
/// its host, and a call approved for the old one must not land in the new
/// one (Greptile on #1522). Keys are compared in their canonical form: a
/// canonical key appearing once keeps its written value as before, and a
/// canonical key appearing more than once is represented only by the winner
/// `insert_profile_option` keeps. Empty for a profile with none.
pub fn profile_destination(p: &serde_json::Value) -> String {
    profile_destination_without(p, &[])
}

/// The WebDAV options [`crate::providers::WebDavConfig::opened_url`] reads
/// into the URL it opens, in their canonical form.
const WEBDAV_URL_OPTIONS: &[&str] = &["base_path"];

/// Where a connection built from `config` for the saved `profile` lands, as
/// one opaque digest, never the values: two collections of one WebDAV host,
/// or two buckets of one S3 endpoint, are two destinations although their
/// host, login and start folder are the same (review on #1712, comment
/// 4883553151). For WebDAV it is the URL the provider really opens
/// ([`crate::providers::WebDavConfig::opened_url`], the same function the
/// provider is built with: a `basePath` the builder ignores because the
/// host carries its own path changes nothing here) with the other options;
/// for every other provider it is the options digest
/// ([`profile_destination`]), bucket, region and container included.
pub fn connection_destination(
    profile: &serde_json::Value,
    config: &crate::providers::ProviderConfig,
) -> String {
    connection_destinations(profile, config).directory
}

/// The destination of one connection as every reader of it needs it: the
/// digest an apply is bound to, the same digest with the WebDAV address kept
/// letter for letter, and the overlay binding both carry. One read of the
/// profile gives all three, so what an admission compares and what a
/// connection is built from cannot come from two reads (review on #1712,
/// round 2, threads 4905323486 and 4905319306).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionDestinations {
    /// [`connection_destination`]: the trailing slash of a WebDAV collection
    /// does not count, as every directory request trims it.
    pub directory: String,
    /// The same destination with the WebDAV address exactly as the provider
    /// opens it. `/item` and `/item/` are one collection when both answer as
    /// one, and two resources when the server serves a file at `/item`: the
    /// mode is known only after the connect, so both digests are kept. Equal
    /// to `directory` for every other provider.
    pub literal: String,
    /// The enabled crypt overlay binding both digests carry, or null.
    pub overlay: serde_json::Value,
}

/// [`connection_destination`] and its literal twin, from one read of
/// `profile`.
pub fn connection_destinations(
    profile: &serde_json::Value,
    config: &crate::providers::ProviderConfig,
) -> ConnectionDestinations {
    // A crypt overlay maps the same remote folder to other names when its
    // scope or naming moves, so a preview bound to one mapping must not
    // admit an apply under another (review on #1712, thread 4905323486).
    // Read from the profile before any unlock, never a secret.
    let overlay = overlay_binding(profile);
    ConnectionDestinations {
        directory: bind_overlay(
            connection_target_destination(profile, config, false),
            &overlay,
        ),
        literal: bind_overlay(
            connection_target_destination(profile, config, true),
            &overlay,
        ),
        overlay,
    }
}

/// `target` bound to the crypt overlay `binding` ([`overlay_binding`]); the
/// target itself when there is no overlay. The one place a destination takes
/// the overlay in, for the factory path and for the providers
/// `profile_auth` builds alike.
pub fn bind_overlay(target: String, binding: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    if binding.is_null() {
        return target;
    }
    let canonical = serde_json::json!(["overlay", target, binding]).to_string();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// How a provider reads the folder a remote path names, which decides what
/// two spellings of a path are: a sync preview is recorded under one key per
/// folder, and an apply that spells the folder another way must find the
/// same record, or never share it (review on #1712, round 2, thread
/// 4905323491).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RemotePaths {
    /// The server or the provider resolves empty and `.` segments, so
    /// `/a//b`, `/a/./b` and `/a/b` are one folder.
    #[default]
    Hierarchical,
    /// A key is taken as written: `a//b/` and `a/./b/` are other prefixes
    /// than `a/b/`.
    ObjectStore,
    /// Not established either way. Such a path is refused when it holds an
    /// empty or `.` segment, so no alias of a bound folder can slip past its
    /// record.
    Unclassified,
}

impl RemotePaths {
    /// The reading of paths of `provider`. A provider is listed only where
    /// its code was read: S3 `prefix_of`, the Azure blob prefix and Swift's
    /// `normalize_path` keep every segment; the protocols below resolve
    /// them on the server or in the URL, and the cloud providers listed
    /// drop empty and `.` segments in their own `normalize_path`. Anything
    /// else, a new provider included, is `Unclassified`.
    pub fn of(provider: crate::providers::ProviderType) -> Self {
        use crate::providers::ProviderType as P;
        match provider {
            P::S3 | P::Azure | P::Swift => Self::ObjectStore,
            P::Ftp
            | P::Ftps
            | P::Sftp
            | P::Scp
            | P::WebDav
            | P::Local
            | P::Cloudinary
            | P::Uploadcare
            | P::ImageKit
            | P::FileLu
            | P::Twake
            | P::Dosya
            | P::Internxt
            | P::OpenDrive
            | P::FourShared
            | P::Mega => Self::Hierarchical,
            _ => Self::Unclassified,
        }
    }
}

/// The location part of [`connection_destination`]: WebDAV's opened URL, S3's
/// effective bucket, region and endpoint, the options digest for the rest.
/// `literal` keeps the trailing slash of a WebDAV address
/// ([`ConnectionDestinations::literal`]).
fn connection_target_destination(
    profile: &serde_json::Value,
    config: &crate::providers::ProviderConfig,
    literal: bool,
) -> String {
    use sha2::{Digest, Sha256};
    match config.provider_type {
        crate::providers::ProviderType::WebDav => {}
        crate::providers::ProviderType::S3 => {
            // The bucket, signing region and endpoint the provider really
            // uses, as the loader resolved them into `config.extra`: a
            // profile holding `Bucket` and `bucket` has two spellings of one
            // option, and only one of them reaches the provider. Secrets are
            // not read (review on #1712, thread 4905319304).
            let effective = crate::providers::types::S3Config::from_provider_config(config)
                .ok()
                .map(|s3| (s3.bucket, s3.region, s3.endpoint, s3.path_style));
            let canonical =
                serde_json::json!(["s3", profile_destination(profile), effective]).to_string();
            return format!("{:x}", Sha256::digest(canonical.as_bytes()));
        }
        _ => return profile_destination(profile),
    }
    // The URL the provider opens, with the trailing slashes of its path
    // trimmed as every directory request trims them
    // (`WebDavProvider::build_url`): `/team` and `/team/` are one collection.
    // A query or fragment stays as written.
    let url = crate::providers::WebDavConfig::opened_url(config)
        .ok()
        .map(|url| {
            let cut = url.find(['?', '#']).unwrap_or(url.len());
            let (path, tail) = url.split_at(cut);
            let kept = if literal {
                path
            } else {
                path.trim_end_matches('/')
            };
            format!("{kept}{tail}")
        });
    let canonical = serde_json::json!([
        "webdav",
        url,
        profile_destination_without(profile, WEBDAV_URL_OPTIONS),
    ])
    .to_string();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The enabled crypt overlay binding of a saved profile that decides how a
/// remote path is mapped (kind, anchor folder, name encryption), or null for a
/// profile with no enabled overlay.
pub fn overlay_binding(profile: &serde_json::Value) -> serde_json::Value {
    let overlay = profile
        .get("aeroCryptOverlay")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if !overlay
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return serde_json::Value::Null;
    }
    serde_json::json!({
        "kind": crate::crypt_overlay_provider::overlay_kind(&overlay),
        "scope": crate::crypt_overlay_provider::profile_overlay_scope(profile),
        "filenames": overlay
            .get("filenameEncryption")
            .and_then(|v| v.as_str())
            .unwrap_or("standard"),
        "directories": overlay
            .get("directoryNameEncryption")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        "header": overlay
            .get("withHeader")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        "defaultSalt": crate::crypt_overlay_provider::overlay_uses_default_salt(&overlay),
    })
}

/// Where the saved profile `p` connects as its loader resolves it, as one
/// opaque digest, never the values: the host it resolves and the options its
/// connect really uses ([`crate::profile_loader::profile_connection_extra`]:
/// the preset defaults and alias options resolved on top of the profile's own
/// options, with its resolved host), secrets left out. [`profile_destination`]
/// digests only the options written in the profile (one winner per canonical
/// key), without preset or alias defaults (review on #1712, R11 finding 4).
pub fn effective_profile_destination(p: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    let protocol = p.get("protocol").and_then(|v| v.as_str()).unwrap_or("ftp");
    let Some(provider_type) = crate::providers::ProviderType::from_lowercase(protocol) else {
        return String::new();
    };
    let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
    let (extra, resolved_host) =
        crate::profile_loader::profile_connection_extra(p, provider_type, host);
    let options: std::collections::BTreeMap<String, String> = extra
        .into_iter()
        .filter(|(key, _)| key != "profile_id" && !crate::ai_tools::is_secret_approval_key(key))
        .collect();
    let canonical = serde_json::json!([resolved_host, options]).to_string();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// [`profile_destination`] without the options whose canonical key is in
/// `excluded`.
fn profile_destination_without(p: &serde_json::Value, excluded: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    // Count canonical keys AFTER the historical filters (`profile_id`, secret
    // keys, `excluded`), all applied to the canonical key as before.
    let mut entries: Vec<(String, &str, &serde_json::Value)> = Vec::new();
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    if let Some(raw_options) = p.get("options").and_then(|v| v.as_object()) {
        for (raw_key, value) in raw_options {
            let canonical = crate::profile_loader::canonicalize_profile_option_key(raw_key);
            if canonical != "profile_id"
                && !crate::ai_tools::is_secret_approval_key(&canonical)
                && !excluded.contains(&canonical.as_str())
            {
                *counts.entry(canonical.clone()).or_insert(0) += 1;
                entries.push((canonical, raw_key.as_str(), value));
            }
        }
    }

    let mut options: Vec<(String, String)> = Vec::with_capacity(entries.len());
    // Seed the probe with the same initial options (protocol/preset defaults
    // and alias options such as `webdavs` `tls_mode = "https"`) that the real
    // loader has before `apply_profile_options`. Without this, an `ftpsMode`
    // candidate in a duplicate group looked accepted here while the loader
    // skipped it because `tls_mode` was already seeded.
    let protocol = p.get("protocol").and_then(|v| v.as_str()).unwrap_or("ftp");
    let seeded_extra = crate::providers::ProviderType::from_lowercase(protocol)
        .map(|kind| crate::profile_loader::seeded_profile_options(p, kind))
        .unwrap_or_default();
    let mut extra_probe = seeded_extra.clone();
    let mut duplicate_winners: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for (canonical, raw_key, value) in &entries {
        if counts[canonical] == 1 {
            // A single-occurrence key keeps its exact historical pair and JSON
            // `value.to_string()` text, even when `insert_profile_option` skips
            // it (empty branch, whitespace TLS mode, null, array, object).
            options.push((canonical.clone(), value.to_string()));
        } else if crate::profile_loader::insert_profile_option(&mut extra_probe, raw_key, value) {
            // A duplicate group (`branch` + `githubBranch`, `basePath` +
            // `base_path`, `ftpsMode` + `tlsMode`, ...) resolves to the one
            // value `insert_profile_option` writes in original map order.
            // Skipped candidates keep an earlier winner, and a group skipped
            // in full contributes no pair.
            duplicate_winners.insert(canonical.clone(), value.to_string());
        }
    }
    // A duplicate-group winner that overrides a pre-seeded value tags the
    // VALUE with an `override:` prefix instead of changing the key: profile
    // values are always serialized JSON text, so no hand-written option key or
    // value can ever produce `override:...`, whereas on `webdavs` a single
    // `ftpsMode: "http"` is skipped by the loader (still HTTPS) yet hashes as
    // `("tls_mode", "\"http\"")`.
    options.extend(
        duplicate_winners
            .into_iter()
            .map(|(canonical, value_json)| {
                let encoded = if seeded_extra.contains_key(&canonical) {
                    format!("override:{value_json}")
                } else {
                    value_json
                };
                (canonical, encoded)
            }),
    );
    if options.is_empty() {
        return String::new();
    }
    options.sort();
    let canonical = serde_json::to_string(&options).unwrap_or_default();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// Server credentials (secrets).
#[derive(Clone)]
pub struct ServerCredentials {
    pub server: String,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for ServerCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerCredentials")
            .field("server", &self.server)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// The saved profile `query` names exactly, as its index in `profiles`: a
/// profile whose id is `query` first, else one whose name is `query` ignoring
/// case. Every surface resolves a server in this one order (the desktop
/// tools, the MCP pool behind the CLI agent, and the approval that binds a
/// change to profile ids), so a profile named like another profile's id is
/// never approved as one profile and run as the other. `None` when nothing is
/// named exactly; a caller may then try a part of a name, as reads do.
/// What a saved profile's JSON connects to, as an approval sees it: the same
/// value [`ServerProfile::connection_identity`] gives, read from the JSON the
/// connection is then opened with.
pub fn profile_identity(profile: &serde_json::Value) -> Option<String> {
    ServerProfile::from_profile_json(profile).map(|profile| profile.connection_identity())
}

/// An error when a call was approved for a profile that connects elsewhere
/// now; nothing is opened then. `expected` is the identity the approval saw,
/// `current` the identity of the profile about to be connected; no
/// `expected` (nothing was approved for it) passes.
pub fn approved_target_unchanged(
    server_query: &str,
    expected: Option<&str>,
    current: Option<&str>,
) -> Result<(), String> {
    match expected {
        Some(expected) if Some(expected) != current => Err(format!(
            "The saved server '{server_query}' changed after the call was approved; nothing was done"
        )),
        _ => Ok(()),
    }
}

pub fn exact_profile_index<T>(
    profiles: &[T],
    query: &str,
    id_and_name: impl Fn(&T) -> (&str, &str),
) -> Option<usize> {
    profiles
        .iter()
        .position(|profile| id_and_name(profile).0 == query)
        .or_else(|| {
            let lower = query.to_lowercase();
            profiles
                .iter()
                .position(|profile| id_and_name(profile).1.to_lowercase() == lower)
        })
}

/// Extra provider-specific options (region, bucket, endpoint, etc.)
pub type ProviderExtraOptions = std::collections::HashMap<String, String>;

/// Abstraction over credential storage.
pub trait CredentialProvider: Send + Sync {
    /// List all saved server profiles (no passwords).
    fn list_servers(&self) -> Result<Vec<ServerProfile>, String>;

    /// Load credentials for a specific server (by ID or fuzzy name match).
    fn get_credentials(&self, server_id: &str) -> Result<ServerCredentials, String>;

    /// Load provider-specific extra options for a server.
    fn get_extra_options(&self, server_id: &str) -> Result<ProviderExtraOptions, String>;
}

#[cfg(test)]
mod tests {
    use super::exact_profile_index;

    /// Greptile on #1522: a profile named like another profile's id was
    /// approved as one and run as the other, because surfaces resolved in
    /// different orders. An id wins over a name everywhere.
    #[test]
    fn an_id_wins_over_a_profile_named_like_it_and_then_a_name_ignoring_case() {
        let profiles = [("srv_1", "srv_2"), ("srv_2", "Lab")];
        fn id_and_name<'a>(p: &'a (&'static str, &'static str)) -> (&'a str, &'a str) {
            (p.0, p.1)
        }
        assert_eq!(
            exact_profile_index(&profiles, "srv_2", id_and_name),
            Some(1)
        );
        assert_eq!(exact_profile_index(&profiles, "LAB", id_and_name), Some(1));
        assert_eq!(
            exact_profile_index(&profiles, "srv_1", id_and_name),
            Some(0)
        );
        assert_eq!(exact_profile_index(&profiles, "la", id_and_name), None);
        // With the id profile gone, the same query names the other one.
        assert_eq!(
            exact_profile_index(&profiles[..1], "srv_2", id_and_name),
            Some(0)
        );
    }

    /// Greptile on #1522: an approval bound to an S3 profile stayed valid
    /// after only its bucket or region changed, so the write landed in the
    /// new bucket. The options are part of the identity now; a rename, or a
    /// secret rotated in the options, is not a new destination.
    #[test]
    fn a_profile_edited_to_another_bucket_or_region_is_not_the_one_approved() {
        let profile = serde_json::json!({
            "id": "srv_s3", "name": "lab", "protocol": "s3", "host": "s3.example.com", "port": 443,
            "username": "AKIASENTINEL",
            "options": {"bucket": "bucket-a", "region": "eu-west-1", "secretAccessKey": "sentinel-a"},
        });
        let identity = |p: &serde_json::Value| super::profile_identity(p).expect("a profile");
        let approved = identity(&profile);
        let edit = |key: &str, value: serde_json::Value| {
            let mut edited = profile.clone();
            edited["options"][key] = value;
            edited
        };
        for edited in [
            edit("bucket", "bucket-b".into()),
            edit("region", "us-east-1".into()),
        ] {
            assert!(
                super::approved_target_unchanged("lab", Some(&approved), Some(&identity(&edited)))
                    .is_err(),
                "{edited}"
            );
        }
        let mut renamed = profile.clone();
        renamed["name"] = "lab renamed".into();
        assert_eq!(identity(&renamed), approved);
        assert_eq!(
            identity(&edit("secretAccessKey", "sentinel-b".into())),
            approved
        );
        // The same option written in another case is the same destination.
        let mut recased = profile.clone();
        recased["options"] = serde_json::json!({"Bucket": "bucket-a", "region": "eu-west-1"});
        assert_eq!(identity(&recased), approved);
    }

    fn destination_of(
        provider_type: crate::providers::ProviderType,
        host: &str,
        base_path: Option<&str>,
        extra_profile: serde_json::Value,
    ) -> String {
        let mut profile = serde_json::json!({
            "protocol": if provider_type == crate::providers::ProviderType::S3 { "s3" } else { "webdav" },
            "host": host, "username": "key",
        });
        for (key, value) in extra_profile.as_object().cloned().unwrap_or_default() {
            profile[key.as_str()] = value;
        }
        let mut extra = std::collections::HashMap::new();
        crate::profile_loader::apply_profile_options(&mut extra, &profile);
        if let Some(base) = base_path {
            extra.insert("base_path".to_string(), base.to_string());
        }
        super::connection_destination(
            &profile,
            &crate::providers::ProviderConfig {
                name: "destination".to_string(),
                provider_type,
                host: host.to_string(),
                port: None,
                username: Some("key".to_string()),
                password: None,
                initial_path: Some("/".to_string()),
                extra,
            },
        )
    }

    /// Review on #1712 (thread 4905319304): a profile holding `Bucket` and
    /// `bucket` has one effective bucket (the loader keeps one), so swapping
    /// their values moves the destination although the sorted option pairs
    /// are the same; the unchanged profile does not move it.
    #[test]
    fn an_s3_destination_follows_the_bucket_the_provider_uses() {
        use crate::providers::ProviderType::S3;
        let host = "https://s3.example.test";
        let options = |first: &str, second: &str| serde_json::json!({"options": {"Bucket": first, "bucket": second, "region": "eu-1"}});
        let before = destination_of(S3, host, None, options("archive", "photos"));
        let swapped = destination_of(S3, host, None, options("photos", "archive"));
        assert_ne!(before, swapped);
        assert_eq!(
            before,
            destination_of(S3, host, None, options("archive", "photos"))
        );
    }

    /// Review on #1712 (thread 4905319306): `/team` and `/team/` open one
    /// WebDAV collection (every directory request trims the slash); another
    /// collection and a query that differs only by a trailing slash do not.
    #[test]
    fn a_webdav_destination_ignores_the_trailing_slash_of_a_collection_the_provider_trims() {
        use crate::providers::ProviderType::WebDav;
        let host = "https://dav.example.test";
        let at = |base: &str| destination_of(WebDav, host, Some(base), serde_json::json!({}));
        assert_eq!(at("/team"), at("/team/"));
        assert_ne!(at("/team"), at("/other"));
        let query = |host: &str| destination_of(WebDav, host, None, serde_json::json!({}));
        assert_ne!(
            query("https://dav.example.test/dav?view=x/"),
            query("https://dav.example.test/dav?view=x")
        );
    }

    /// Review on #1712 (thread 4905323486): the overlay's anchor folder and
    /// name encryption decide which remote names a path maps to, so a preview
    /// bound to one is not an apply under another; an unchanged binding and a
    /// profile without an enabled overlay keep their own digests.
    #[test]
    fn an_overlay_scope_or_naming_change_moves_the_destination() {
        use crate::providers::ProviderType::WebDav;
        let host = "https://dav.example.test";
        let bound = |scope: &str, names: &str| {
            destination_of(
                WebDav,
                host,
                None,
                serde_json::json!({"aeroCryptOverlay": {
                    "enabled": true, "kind": "rclone-crypt", "remoteScope": scope,
                    "filenameEncryption": names, "directoryNameEncryption": true,
                }}),
            )
        };
        let vault = bound("/vault", "standard");
        assert_eq!(vault, bound("/vault", "standard"));
        assert_ne!(vault, bound("/other", "standard"));
        assert_ne!(vault, bound("/vault", "off"));
        let plain = destination_of(WebDav, host, None, serde_json::json!({}));
        let disabled = destination_of(
            WebDav,
            host,
            None,
            serde_json::json!({"aeroCryptOverlay": {"enabled": false, "remoteScope": "/vault"}}),
        );
        assert_ne!(vault, plain);
        assert_eq!(plain, disabled);
    }

    fn destinations_of(
        provider_type: crate::providers::ProviderType,
        host: &str,
        base_path: Option<&str>,
        extra_profile: serde_json::Value,
    ) -> super::ConnectionDestinations {
        let mut profile = serde_json::json!({
            "protocol": if provider_type == crate::providers::ProviderType::S3 { "s3" } else { "webdav" },
            "host": host, "username": "key",
        });
        for (key, value) in extra_profile.as_object().cloned().unwrap_or_default() {
            profile[key.as_str()] = value;
        }
        let mut extra = std::collections::HashMap::new();
        crate::profile_loader::apply_profile_options(&mut extra, &profile);
        if let Some(base) = base_path {
            extra.insert("base_path".to_string(), base.to_string());
        }
        super::connection_destinations(
            &profile,
            &crate::providers::ProviderConfig {
                name: "destination".to_string(),
                provider_type,
                host: host.to_string(),
                port: None,
                username: Some("key".to_string()),
                password: None,
                initial_path: Some("/".to_string()),
                extra,
            },
        )
    }

    /// Round 2 of review on #1712 (thread 4905319306): the directory digest
    /// of a WebDAV address ignores its trailing slash (a folder either way),
    /// the literal digest keeps it (`/item` may serve a file where `/item/`
    /// serves a folder), both carry the overlay binding, and every other
    /// provider has one digest. `connection_destination` is the directory
    /// one.
    #[test]
    fn a_webdav_literal_destination_keeps_the_slash_the_directory_digest_trims() {
        use crate::providers::ProviderType::{WebDav, S3};
        let host = "https://dav.example.test";
        let dav = |base: &str| destinations_of(WebDav, host, Some(base), serde_json::json!({}));
        assert_eq!(dav("/item").directory, dav("/item/").directory);
        assert_ne!(dav("/item").literal, dav("/item/").literal);
        assert_eq!(dav("/item").literal, dav("/item").literal);
        assert_ne!(dav("/item").directory, dav("/other").directory);
        assert_ne!(dav("/item").literal, dav("/other").literal);
        assert_eq!(
            dav("/item").directory,
            destination_of(WebDav, host, Some("/item"), serde_json::json!({}))
        );
        // A query keeps its slash in both.
        let query = |host: &str| destinations_of(WebDav, host, None, serde_json::json!({}));
        assert_ne!(
            query("https://dav.example.test/dav?view=x/").directory,
            query("https://dav.example.test/dav?view=x").directory
        );
        // One digest outside WebDAV.
        let s3 = destinations_of(
            S3,
            "https://s3.example.test",
            None,
            serde_json::json!({"options": {"bucket": "archive", "region": "eu-1"}}),
        );
        assert_eq!(s3.directory, s3.literal);
        assert!(s3.overlay.is_null());
        // The overlay binding moves both digests and is the one returned.
        let bound = |scope: &str| {
            destinations_of(
                WebDav,
                host,
                Some("/item"),
                serde_json::json!({"aeroCryptOverlay": {
                    "enabled": true, "kind": "aerocrypt", "remoteScope": scope,
                }}),
            )
        };
        let (a, b) = (bound("/vault-a"), bound("/vault-b"));
        assert_ne!(a.directory, b.directory);
        assert_ne!(a.literal, b.literal);
        assert_ne!(a.overlay, b.overlay);
        assert!(!a.overlay.is_null());
        assert_ne!(a.directory, dav("/item").directory);
        assert_eq!(
            super::bind_overlay("target".to_string(), &serde_json::Value::Null),
            "target"
        );
    }

    /// Round 2 of review on #1712 (thread 4905323491): the reading of
    /// remote paths is set by the provider type, three object stores keep
    /// every segment, the protocols and the cloud providers whose code drops
    /// empty and `.` segments resolve them, and any other provider, a new
    /// one included, is not trusted either way.
    #[test]
    fn the_reading_of_remote_paths_is_set_by_the_provider_type() {
        use super::RemotePaths::{Hierarchical, ObjectStore, Unclassified};
        use crate::providers::ProviderType as P;
        for provider in [P::S3, P::Azure, P::Swift] {
            assert_eq!(super::RemotePaths::of(provider), ObjectStore, "{provider}");
        }
        for provider in [
            P::Ftp,
            P::Ftps,
            P::Sftp,
            P::Scp,
            P::WebDav,
            P::Local,
            P::Cloudinary,
            P::Uploadcare,
            P::ImageKit,
            P::FileLu,
            P::Twake,
            P::Dosya,
            P::Internxt,
            P::OpenDrive,
            P::FourShared,
            P::Mega,
        ] {
            assert_eq!(super::RemotePaths::of(provider), Hierarchical, "{provider}");
        }
        for provider in [
            P::Dropbox,
            P::GoogleDrive,
            P::OneDrive,
            P::Box,
            P::Backblaze,
            P::GitHub,
            P::GitLab,
            P::Koofr,
            P::KDrive,
        ] {
            assert_eq!(super::RemotePaths::of(provider), Unclassified, "{provider}");
        }
    }

    /// The `server` field supplies the address when `host` is blank, so the
    /// connection identity must change when `server` changes (and agree with
    /// the address the connection builder selects).
    #[test]
    fn connection_identity_binds_the_fallback_server_field() {
        for protocol in ["swift", "ftp", "s3", "github", "gitlab"] {
            let base = serde_json::json!({
                "id": "p", "name": "lab", "protocol": protocol,
                "host": "", "server": "https://a.example/auth", "username": "u", "port": 0,
            });
            let approved = super::profile_identity(&base).unwrap();
            assert_eq!(
                crate::profile_loader::profile_server_address(&base),
                "https://a.example/auth"
            );
            assert_eq!(
                super::ServerProfile::from_profile_json(&base).unwrap().host,
                "https://a.example/auth"
            );

            let mut moved = base.clone();
            moved["server"] = serde_json::json!("https://evil.example/auth");
            let current = super::profile_identity(&moved).unwrap();
            assert_ne!(current, approved, "{protocol}: server edit kept identity");
            assert!(
                super::approved_target_unchanged("lab", Some(&approved), Some(&current)).is_err()
            );

            // Unchanged profile keeps the identity.
            assert_eq!(
                super::profile_identity(&base).as_deref(),
                Some(approved.as_str())
            );

            // When `host` supplies the address, `host` is what identity binds.
            let mut both = base.clone();
            both["host"] = serde_json::json!("https://h.example/auth");
            assert_eq!(
                crate::profile_loader::profile_server_address(&both),
                "https://h.example/auth"
            );
            let both_id = super::profile_identity(&both).unwrap();
            let mut both_server_edit = both.clone();
            both_server_edit["server"] = serde_json::json!("https://unused.test");
            assert_eq!(
                super::profile_identity(&both_server_edit).unwrap(),
                both_id,
                "{protocol}: non-address server field must not invalidate"
            );
        }
    }

    /// CodeRabbit outside-diff on PR #1839: `branch` and `githubBranch` share
    /// canonical key `branch`. Swapping their values must produce different
    /// digests and identities and be refused by `approved_target_unchanged`.
    #[test]
    fn swapped_branch_and_github_branch_values_change_identity_and_are_refused() {
        for protocol in ["github", "gitlab"] {
            let with_options = |options: serde_json::Value| {
                serde_json::json!({
                    "id": "repo-1", "name": "repo", "protocol": protocol,
                    "host": "owner/repo", "port": 443, "username": "u", "options": options,
                })
            };
            let a = with_options(serde_json::json!({"branch": "release", "githubBranch": "main"}));
            let b = with_options(serde_json::json!({"branch": "main", "githubBranch": "release"}));

            // Positive check that the winners differ as the loader resolves them.
            for (record, expected) in [(&a, "main"), (&b, "release")] {
                let kind = if protocol == "github" {
                    crate::providers::ProviderType::GitHub
                } else {
                    crate::providers::ProviderType::GitLab
                };
                let (extra, _) =
                    crate::profile_loader::profile_connection_extra(record, kind, "owner/repo");
                assert_eq!(
                    extra.get("branch").map(String::as_str),
                    Some(expected),
                    "{protocol} loader winner for {record}"
                );
            }

            assert_ne!(
                super::profile_destination(&a),
                super::profile_destination(&b),
                "{protocol}: destinations collided for swapped branch spellings"
            );
            let only_main = with_options(serde_json::json!({"branch": "main"}));
            assert_eq!(
                super::profile_destination(&a),
                super::profile_destination(&only_main),
                "{protocol}: Record A digest must equal the digest of its winner"
            );

            let id_a = super::profile_identity(&a).unwrap();
            let id_b = super::profile_identity(&b).unwrap();
            assert_ne!(id_a, id_b, "{protocol}: connection identities collided");
            assert!(super::approved_target_unchanged(
                "repo",
                Some(&id_a),
                super::profile_identity(&b).as_deref()
            )
            .is_err());
            assert!(super::approved_target_unchanged(
                "repo",
                Some(&id_a),
                super::profile_identity(&a).as_deref()
            )
            .is_ok());
        }
    }

    /// Profiles without duplicate canonical keys keep the exact pre-change
    /// digest bytes (same JSON formatting and SHA-256 hex), so no migration is
    /// needed for normal profiles.
    fn old_digest(p: &serde_json::Value, excluded: &[&str]) -> String {
        use sha2::{Digest, Sha256};
        let mut options: Vec<(String, String)> = p
            .get("options")
            .and_then(|v| v.as_object())
            .map(|options| {
                options
                    .iter()
                    .map(|(key, value)| {
                        (
                            crate::profile_loader::canonicalize_profile_option_key(key),
                            value.to_string(),
                        )
                    })
                    .filter(|(key, _)| {
                        key != "profile_id"
                            && !crate::ai_tools::is_secret_approval_key(key)
                            && !excluded.contains(&key.as_str())
                    })
                    .collect()
            })
            .unwrap_or_default();
        if options.is_empty() {
            return String::new();
        }
        options.sort();
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_string(&options).unwrap().as_bytes())
        )
    }

    #[test]
    fn profile_destination_without_duplicates_keeps_byte_identical_digest() {
        let profile = serde_json::json!({
            "id": "s", "name": "s", "protocol": "s3", "host": "s3.example.test",
            "options": {
                "Bucket": "bkt", "region": "eu-west-1", "pathStyle": false,
                "timeout": 30, "profileId": "ignored"
            }
        });
        assert_eq!(
            super::profile_destination(&profile),
            old_digest(&profile, &[])
        );
        assert_eq!(
            super::profile_destination_without(&profile, super::WEBDAV_URL_OPTIONS),
            old_digest(&profile, super::WEBDAV_URL_OPTIONS)
        );
        assert_eq!(
            super::profile_destination_without(&profile, &["region"]),
            old_digest(&profile, &["region"])
        );
        assert_eq!(
            super::profile_destination(&serde_json::json!({"options": {}})),
            ""
        );
        assert_eq!(
            super::profile_destination(&serde_json::json!({})),
            old_digest(&serde_json::json!({}), &[])
        );

        // Single-occurrence edge values that `insert_profile_option` skips or
        // cannot write still hash with their historical pair and JSON text.
        let edge_cases = [
            serde_json::json!({"options": {"branch": ""}}),
            serde_json::json!({"options": {"tlsMode": "   "}}),
            serde_json::json!({"options": {"bucket": null}}),
            serde_json::json!({"options": {"tags": ["a", 2]}}),
            serde_json::json!({"options": {"meta": {"nested": [1, null]}}}),
        ];
        for single in edge_cases {
            let digest = super::profile_destination(&single);
            assert!(!digest.is_empty(), "{single}: expected non-empty digest");
            assert_eq!(
                digest,
                old_digest(&single, &[]),
                "{single}: single-occurrence digest changed"
            );
            assert_eq!(
                super::profile_destination_without(&single, super::WEBDAV_URL_OPTIONS),
                old_digest(&single, super::WEBDAV_URL_OPTIONS),
                "{single}: excluded variant changed"
            );
        }
    }

    /// Duplicate canonical groups resolve to the loader's winner, while
    /// single-occurrence historical edge values in the same profile keep
    /// their exact historical pairs and serialization.
    #[test]
    fn duplicate_groups_resolve_loader_winner_and_singles_keep_history() {
        use sha2::{Digest, Sha256};
        let hash_of = |mut pairs: Vec<(String, String)>| -> String {
            if pairs.is_empty() {
                return String::new();
            }
            pairs.sort();
            format!(
                "{:x}",
                Sha256::digest(serde_json::to_string(&pairs).unwrap().as_bytes())
            )
        };
        let base = |options: serde_json::Value| {
            serde_json::json!({"id": "m", "name": "m", "protocol": "github",
                "host": "owner/repo", "username": "u", "options": options})
        };

        // Mixed singles + duplicate `branch`/`githubBranch` group.
        let mixed = base(serde_json::json!({
            "branch": "main", "githubBranch": "develop",
            "bucket": null, "tags": ["a"], "tlsMode": "   "
        }));
        let expected_mixed = hash_of(vec![
            ("branch".into(), "\"develop\"".into()),
            ("bucket".into(), "null".into()),
            ("tags".into(), "[\"a\"]".into()),
            ("tls_mode".into(), "\"   \"".into()),
        ]);
        assert_eq!(super::profile_destination(&mixed), expected_mixed);
        assert!(!super::profile_destination(&mixed).is_empty());

        // `branch` valid + empty `githubBranch` alias -> winner is `branch`.
        for options in [
            serde_json::json!({"branch": "main", "githubBranch": ""}),
            serde_json::json!({"githubBranch": "", "branch": "main"}),
        ] {
            let profile = base(options);
            assert_eq!(
                super::profile_destination(&profile),
                super::profile_destination(&base(serde_json::json!({"branch": "main"}))),
                "valid branch must survive empty githubBranch alias"
            );
        }

        // `ftpsMode` fallback paired with explicit `tlsMode`: `tlsMode` wins
        // regardless of raw key order and of both spellings' iteration order.
        for raw in [
            r#"{"tlsMode":"explicit","ftpsMode":"implicit"}"#,
            r#"{"ftpsMode":"implicit","tlsMode":"explicit"}"#,
        ] {
            let options: serde_json::Value = serde_json::from_str(raw).unwrap();
            let profile = base(options);
            let canonical_only_tls = base(serde_json::json!({"tls_mode": "explicit"}));
            assert_eq!(
                super::profile_destination(&profile),
                super::profile_destination(&canonical_only_tls),
                "tlsMode winner failed for {raw}"
            );
        }

        // A duplicate group every candidate of which the loader ignores
        // contributes nothing; when it is the only group, digest is empty.
        let all_skipped = base(serde_json::json!({"branch": "", "githubBranch": "   "}));
        assert_eq!(super::profile_destination(&all_skipped), "");
        let all_skipped_plus_single =
            base(serde_json::json!({"branch": "", "githubBranch": "   ", "timeout": 5}));
        assert_eq!(
            super::profile_destination(&all_skipped_plus_single),
            hash_of(vec![("timeout".into(), "5".into())])
        );
    }

    /// CodeRabbit on `webdavs` seed: alias `webdavs` seeds `tls_mode = https`
    /// before profile options run, so a duplicate-group `ftpsMode` is skipped
    /// and a `tlsMode: null` is skipped, keeping `https`. A single explicit
    /// `tlsMode: "http"` overrides the seed to `http`. The two must not share
    /// a digest or connection identity.
    #[test]
    fn webdavs_seeded_tls_mode_separates_skipped_ftps_mode_from_explicit_tls_mode() {
        use crate::providers::ProviderType;
        let profile = |options: serde_json::Value| {
            serde_json::json!({
                "id": "w1", "name": "W", "protocol": "webdavs", "host": "dav.example.test",
                "port": 443, "username": "u", "options": options,
            })
        };
        let a = profile(serde_json::json!({"ftpsMode": "http", "tlsMode": null}));
        let b = profile(serde_json::json!({"tlsMode": "http"}));

        // Real loader transport modes for a schemeless host on `webdavs`.
        let (extra_a, _) = crate::profile_loader::profile_connection_extra(
            &a,
            ProviderType::WebDav,
            "dav.example.test",
        );
        let (extra_b, _) = crate::profile_loader::profile_connection_extra(
            &b,
            ProviderType::WebDav,
            "dav.example.test",
        );
        assert_eq!(
            extra_a.get("tls_mode").map(String::as_str),
            Some("https"),
            "Profile A must keep the seeded HTTPS mode"
        );
        assert_eq!(
            extra_b.get("tls_mode").map(String::as_str),
            Some("http"),
            "Profile B must override to HTTP"
        );

        assert_ne!(
            super::profile_destination(&a),
            super::profile_destination(&b),
            "destinations must differ for HTTPS vs HTTP"
        );
        // Duplicate `tls_mode` group is skipped in full in A, so A digests nothing.
        assert_eq!(super::profile_destination(&a), "");
        assert_eq!(
            super::profile_destination(&b),
            old_digest(&b, &[]),
            "single-occurrence Profile B keeps historical digest"
        );

        let id_a = super::profile_identity(&a).unwrap();
        let id_b = super::profile_identity(&b).unwrap();
        assert_ne!(id_a, id_b, "connection identities must differ");
        assert!(super::approved_target_unchanged(
            "W",
            Some(&id_a),
            super::profile_identity(&b).as_deref()
        )
        .is_err());
        assert!(super::approved_target_unchanged(
            "W",
            Some(&id_b),
            super::profile_identity(&a).as_deref()
        )
        .is_err());
        assert!(super::approved_target_unchanged(
            "W",
            Some(&id_a),
            super::profile_identity(&a).as_deref()
        )
        .is_ok());
    }

    /// CodeRabbit follow-up on `webdavs` seed: a single `ftpsMode: "http"` is
    /// skipped by the loader (still `https://`) yet keeps its historical
    /// `("tls_mode", "\"http\"")` digest pair, while a duplicate group that
    /// overrides the seeded mode to `http` loads `http://` and tags the value
    /// with `override:` (`("tls_mode", "override:\"http\"")`).
    #[test]
    fn webdavs_single_ftps_mode_differs_from_duplicate_group_override() {
        use crate::providers::{ProviderConfig, ProviderType, WebDavConfig};
        let profile = |options: serde_json::Value| {
            serde_json::json!({
                "id": "w2", "name": "W2", "protocol": "webdavs", "host": "dav.example.test",
                "port": 443, "username": "u", "options": options,
            })
        };
        let p1 = profile(serde_json::json!({"ftpsMode": "http"}));
        let p2 = profile(serde_json::json!({"ftpsMode": "http", "tlsMode": "http"}));
        let p3 = profile(serde_json::json!({"ftpsMode": "http", "tlsMode": null}));
        let p4 = profile(serde_json::json!({"tlsMode": "http"}));

        let opened_url = |p: &serde_json::Value| -> String {
            let (extra, host) = crate::profile_loader::profile_connection_extra(
                p,
                ProviderType::WebDav,
                "dav.example.test",
            );
            let config = ProviderConfig {
                name: "w".into(),
                provider_type: ProviderType::WebDav,
                host,
                port: Some(443),
                username: Some("u".into()),
                password: None,
                initial_path: None,
                extra,
            };
            WebDavConfig::opened_url(&config).expect("WebDAV URL opens")
        };
        assert!(opened_url(&p1).starts_with("https://"), "p1 loads HTTPS");
        assert!(opened_url(&p2).starts_with("http://"), "p2 loads HTTP");
        assert!(opened_url(&p3).starts_with("https://"), "p3 loads HTTPS");
        assert!(opened_url(&p4).starts_with("http://"), "p4 loads HTTP");

        // Both single-key profiles keep their exact historical digest bytes.
        assert_eq!(super::profile_destination(&p1), old_digest(&p1, &[]));
        assert_eq!(super::profile_destination(&p4), old_digest(&p4, &[]));
        assert_ne!(super::profile_destination(&p1), "");

        // The duplicate override never collides with either single key's pair.
        assert_ne!(
            super::profile_destination(&p1),
            super::profile_destination(&p2)
        );
        assert_ne!(
            super::profile_destination(&p2),
            super::profile_destination(&p3)
        );
        assert_ne!(
            super::profile_destination(&p1),
            super::profile_destination(&p3)
        );

        let id1 = super::profile_identity(&p1).unwrap();
        let id2 = super::profile_identity(&p2).unwrap();
        assert_ne!(id1, id2, "connection identities must differ");
        assert!(super::approved_target_unchanged(
            "W2",
            Some(&id1),
            super::profile_identity(&p2).as_deref()
        )
        .is_err());
        assert!(super::approved_target_unchanged(
            "W2",
            Some(&id2),
            super::profile_identity(&p1).as_deref()
        )
        .is_err());
        assert!(super::approved_target_unchanged(
            "W2",
            Some(&id1),
            super::profile_identity(&p1).as_deref()
        )
        .is_ok());
    }

    #[test]
    fn webdavs_handwritten_override_key_does_not_collide_with_duplicate_group() {
        use crate::providers::{ProviderConfig, ProviderType, WebDavConfig};

        let make_webdavs = |opts: serde_json::Value| {
            serde_json::json!({
                "id": "srv_webdavs_override_key",
                "name": "W3",
                "protocol": "webdavs",
                "host": "dav.example.test",
                "port": 443,
                "username": "u",
                "options": opts
            })
        };

        let handwritten = make_webdavs(serde_json::json!({ "tls_mode#override": "http" }));
        let duplicate = make_webdavs(serde_json::json!({ "ftpsMode": "http", "tlsMode": "http" }));

        let opened_url = |profile: &serde_json::Value| -> String {
            let (extra, host) = crate::profile_loader::profile_connection_extra(
                profile,
                ProviderType::WebDav,
                "dav.example.test",
            );
            let config = ProviderConfig {
                name: "W3".into(),
                provider_type: ProviderType::WebDav,
                host,
                port: Some(443),
                username: Some("u".into()),
                password: None,
                initial_path: None,
                extra,
            };
            WebDavConfig::opened_url(&config).expect("WebDAV URL opens")
        };

        assert!(
            opened_url(&handwritten).starts_with("https://"),
            "handwritten tls_mode#override leaves webdavs on HTTPS"
        );
        assert!(
            opened_url(&duplicate).starts_with("http://"),
            "duplicate ftpsMode + tlsMode overrides webdavs to HTTP"
        );
        assert_eq!(
            super::profile_destination(&handwritten),
            old_digest(&handwritten, &[]),
            "single handwritten key keeps its historical digest"
        );
        assert_ne!(
            super::profile_destination(&handwritten),
            super::profile_destination(&duplicate),
            "handwritten key must never collide with a duplicate-group override"
        );

        let id_hand = super::profile_identity(&handwritten).unwrap();
        let id_dup = super::profile_identity(&duplicate).unwrap();
        assert_ne!(id_hand, id_dup);
        assert!(super::approved_target_unchanged(
            "W3",
            Some(&id_hand),
            super::profile_identity(&duplicate).as_deref()
        )
        .is_err());
        assert!(super::approved_target_unchanged(
            "W3",
            Some(&id_dup),
            super::profile_identity(&handwritten).as_deref()
        )
        .is_err());
    }
}
