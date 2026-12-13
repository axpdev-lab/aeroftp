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
    pub fn connection_identity(&self) -> String {
        serde_json::json!([
            self.protocol,
            self.host,
            self.port,
            self.username,
            self.initial_path,
            self.provider_id,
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
            host: str_or("host", ""),
            port: p.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16,
            username: str_or("username", ""),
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
/// one (Greptile on #1522). Keys are compared in their canonical form, so a
/// key written two ways is the same option. Empty for a profile with none.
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
    use sha2::{Digest, Sha256};
    let target = connection_target_destination(profile, config);
    // A crypt overlay maps the same remote folder to other names when its
    // scope or naming moves, so a preview bound to one mapping must not
    // admit an apply under another (review on #1712, thread 4905323486).
    // Read from the profile before any unlock, never a secret.
    let overlay = overlay_binding(profile);
    if overlay.is_null() {
        return target;
    }
    let canonical = serde_json::json!(["overlay", target, overlay]).to_string();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The location part of [`connection_destination`]: WebDAV's opened URL, S3's
/// effective bucket, region and endpoint, the options digest for the rest.
fn connection_target_destination(
    profile: &serde_json::Value,
    config: &crate::providers::ProviderConfig,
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
            format!("{}{}", path.trim_end_matches('/'), tail)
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
fn overlay_binding(profile: &serde_json::Value) -> serde_json::Value {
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
/// the preset defaults, and of two keys that are one option the value the
/// loader keeps), secrets left out. [`profile_destination`] digests the
/// options as written and keeps both spellings of an option, so a profile
/// whose `basePath` and `base_path` swap their values keeps its digest there
/// and opens another collection; here it does not (review on #1712, R11
/// finding 4).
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
}
