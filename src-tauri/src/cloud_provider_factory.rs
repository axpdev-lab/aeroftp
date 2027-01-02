// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroCloud Multi-Protocol Provider Factory
// Creates and connects a StorageProvider based on CloudConfig protocol_type

use crate::cloud_config::CloudConfig;
use crate::credential_store;
use crate::profile_loader::S3_TARGET_REGION_META_KEY;
use crate::providers::{
    box_provider::BoxProvider,
    dropbox::{DropboxConfig, DropboxProvider},
    fourshared::FourSharedProvider,
    google_drive::{GoogleDriveConfig, GoogleDriveProvider},
    onedrive::{OneDriveConfig, OneDriveProvider},
    pcloud::PCloudProvider,
    types::{BoxConfig, FourSharedConfig, PCloudConfig, ProviderType},
    zoho_workdrive::{ZohoWorkdriveConfig, ZohoWorkdriveProvider},
    OAuth2Manager, OAuthProvider, ProviderConfig, ProviderFactory, StorageProvider,
    YandexDiskProvider,
};
use secrecy::SecretString;
use std::collections::HashMap;
use tracing::info;

/// Parse a server field that may contain an embedded port, for a provider
/// that addresses a socket (FTP, FTPS, SFTP, SCP and the rest that are not
/// URL builders, [`parse_server_field_for`]).
///
/// Handles formats saved by CloudPanel:
/// - `"hostname"` → `("hostname", None)`
/// - `"hostname:22"` → `("hostname", Some(22))`
/// - `"hostname/webdav/path"` → `("hostname/webdav/path", None)`
/// - `"hostname/webdav/path:80"` → `("hostname/webdav/path", Some(80))` (CloudPanel bug)
/// - `"hostname:80/webdav/path"` → `("hostname/webdav/path", Some(80))` (correct format)
///
/// An HTTP URL (`http[s]://`, `[web]dav[s]://`) is returned as written: its
/// port belongs to its authority, and the slashes after the scheme are not a
/// path, so `https://host:8443` is not split into `https://host` and a port
/// the WebDAV builder would then ignore for a host that carries its own
/// scheme (review on #1712). The S3 builder reads the port of such a URL
/// first too, so it opens the same endpoint either way.
///
/// The split is the one every reader of a server field makes
/// ([`crate::util::endpoint::split_server_field`]); a bracketed IPv6 literal
/// with nothing after it is returned without its brackets, the address a
/// socket connect takes (A3-07).
pub(crate) fn parse_server_field(server: &str) -> (String, Option<u16>) {
    let (host, port) = crate::util::endpoint::split_server_field(server);
    match host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        Some(literal) if !literal.contains(['[', ']']) => (literal.to_string(), port),
        _ => (host, port),
    }
}

/// The host and port a server field of `provider_type` opens, split the one
/// way every reader splits it ([`crate::util::endpoint::split_server_field`]).
/// WebDAV and S3 build a URL from the host, so a bracketed IPv6 literal
/// keeps its brackets and a path after it stays: without them the URL names
/// no host (`http://::1:9000`) or another collection (round 12 on #1712).
/// WebDAV's builder reads the field again, so its text keeps a port the
/// split would leave readable ([`crate::util::endpoint::split_server_field`]);
/// S3's does not, so it takes the once-split host
/// ([`crate::util::endpoint::read_server_field`]).
/// Every other provider takes [`parse_server_field`].
pub(crate) fn parse_server_field_for(
    provider_type: ProviderType,
    server: &str,
) -> (String, Option<u16>) {
    match provider_type {
        // The WebDAV builder reads the field again, so the retained text
        // keeps its port (`split_server_field`). The S3 builder never does:
        // it takes the host once-split, as the field was read before this
        // PR, or `/dav:80:123` would reach the gateway as path `/dav:80:123`
        // instead of `/dav:80` (review on #1712, thread 4905319356).
        ProviderType::WebDav => crate::util::endpoint::split_server_field(server),
        ProviderType::S3 => crate::util::endpoint::read_server_field(server),
        _ => parse_server_field(server),
    }
}

/// The host and port a reader that keeps the port field apart (AeroAgent's
/// `ai_tools`, the AI worker) opens: the field split by
/// [`parse_server_field_for`], a port it names winning over `field_port`.
pub(crate) fn server_address(
    provider_type: ProviderType,
    server: &str,
    field_port: Option<u16>,
) -> (String, Option<u16>) {
    let (host, embedded_port) = parse_server_field_for(provider_type, server);
    (host, embedded_port.or(field_port))
}

/// A saved server field with the profile's port field written into it
/// ([`crate::util::endpoint::server_field_with_port`]): a port the field
/// names itself wins, and the port field is written after the host name, so
/// a bracketed IPv6 literal or a path with a `:` in it keeps the port field
/// (it was dropped for any field holding a `:`).
pub(crate) fn server_field_with_port(host: &str, port: Option<u64>) -> String {
    crate::util::endpoint::server_field_with_port(host, port)
}

/// Create and connect a provider for AeroCloud background sync.
///
/// Dispatches based on `config.protocol_type`:
/// - Direct auth (FTP, SFTP, WebDAV, S3, Azure, MEGA, Filen, Internxt, kDrive, Jottacloud, ...):
///   connects the saved profile `config.server_profile` names through ProviderFactory
/// - OAuth2 (Google Drive, Dropbox, OneDrive, Box, pCloud, Zoho) and OAuth1 (4shared):
///   the OAuth app from the vault and the tokens of that profile, or the app a
///   config written by the old setup wizard carries in connection_params
pub async fn create_cloud_provider(
    config: &CloudConfig,
) -> Result<Box<dyn StorageProvider>, String> {
    Ok(create_cloud_connection(config).await?.provider)
}

/// The provider and the identity of the exact connection settings consumed by its builder.
pub(crate) struct OpenedCloudProvider {
    pub provider: Box<dyn StorageProvider>,
    pub identity: Option<String>,
    pub overlay_binding: serde_json::Value,
    /// The account the connection began with, set by
    /// [`create_cloud_connection`]: every later read made for it (the overlay
    /// binding, the overlay stack) is that account's, and
    /// [`account_unchanged`] proves no switch happened in between.
    pub account: Option<crate::user_partitions::GuiAccountSnapshot>,
    /// The id of the saved profile this connection used, carried from the
    /// one read that chose it: a later read of the profile list can name
    /// another profile if the list changed meanwhile.
    pub profile_id: Option<String>,
    /// The endpoint this connection was built for ([`endpoint_fingerprint`]),
    /// before any folder was placed; `None` for the providers that log in
    /// through an app (OAuth), which have no starting folder to place.
    pub endpoint: Option<String>,
    /// Where an old-preset Jianguoyun profile opens for this run
    /// ([`dav_folder_target`]): a baseline made in the other folder is never
    /// reused. `None` for every other connection.
    pub dav_folder: Option<crate::sync::DavFolderTarget>,
}

impl OpenedCloudProvider {
    /// The account every read made for this connection answers for: the one
    /// it began with, or the legacy owner only when none was active (T9, U9).
    /// `None` before [`create_cloud_connection`] set the capture.
    pub(crate) fn reads_account(&self) -> Option<i64> {
        self.account.as_ref().map(|account| {
            account
                .user
                .unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT)
        })
    }
}

/// Whether a connection option is a secret: how a connection logs in, not
/// where it goes.
pub(crate) fn is_secret_option(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "pass",
        "secret",
        "token",
        "private_key",
        "api_key",
        "credential",
    ]
    .iter()
    .any(|word| key.contains(word))
}

/// What a direct-auth connection connects to: protocol, host, port, user,
/// starting folder and every endpoint option (base path, bucket, region,
/// share), as the builder receives them before the connect. Secrets are left
/// out: a changed password still reaches the same login folder. Held in
/// memory only, to tell whether the saved settings still name the endpoint a
/// session connected to.
fn endpoint_fingerprint(config: &ProviderConfig) -> String {
    let options: std::collections::BTreeMap<&str, &str> = config
        .extra
        .iter()
        .filter(|(key, _)| !is_secret_option(key))
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    identity_digest(serde_json::json!({
        "protocol": format!("{:?}", config.provider_type),
        "host": config.host,
        "port": config.port,
        "username": config.username,
        "initial_path": config.initial_path,
        "options": options,
    }))
}

/// The endpoint the saved settings name now for `config`, read as
/// [`create_cloud_connection`] reads them, with the protocol of the saved
/// profile ([`saved_profile_protocol`]) as every connect takes it; `None`
/// for a protocol that does not connect through the direct-auth builder. Compared with
/// [`OpenedCloudProvider::endpoint`] to tell whether a connection still
/// stands for the saved settings.
///
/// `account` is the connection's ([`OpenedCloudProvider::reads_account`]):
/// the settings compared are that account's, whichever is active by now.
pub(crate) fn current_endpoint_fingerprint(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<Option<String>, String> {
    let protocol = saved_profile_protocol_for(store, config, account);
    let protocol = protocol.as_deref().unwrap_or(&config.protocol_type);
    let Some(provider_type) = direct_provider_type(protocol) else {
        return Ok(None);
    };
    let (_, mut provider_config) = direct_provider_config(store, config, provider_type, account)?;
    let fingerprint = endpoint_fingerprint(&provider_config);
    scrub_secrets(&mut provider_config);
    Ok(Some(fingerprint))
}

/// Hash canonical structured identity without persisting credentials or depending on map order.
pub(crate) fn identity_digest(value: serde_json::Value) -> String {
    use sha2::Digest;
    fn canonical(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(values) => serde_json::Value::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, canonical(value)))
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            ),
            serde_json::Value::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(canonical).collect())
            }
            value => value,
        }
    }
    format!(
        "{:x}",
        sha2::Sha256::digest(canonical(value).to_string().as_bytes())
    )
}

/// Fingerprint the resolved endpoint, account, root and options actually passed to ProviderFactory.
fn resolved_target_identity(
    config: &ProviderConfig,
    binding: &serde_json::Value,
    account: Option<&str>,
) -> Option<String> {
    let account = account.filter(|value| !value.trim().is_empty());
    let (principal, options) = target_selectors(config);
    if account.is_none() && principal.is_none() {
        return None;
    }
    let mut value = serde_json::json!({
        "protocol": config.provider_type.to_string(), "host": config.host, "port": config.port.unwrap_or(config.provider_type.default_port()),
        "principal": principal, "account": account, "root": config.initial_path,
        "options": options, "overlay": overlay_identity(binding),
    });
    // As `gui_target_identity`: a WebDAV profile that opens another endpoint
    // since port honoring changed must not reuse the old endpoint's baseline.
    if let Some(endpoint) = webdav_endpoint_binding(config) {
        value["endpoint"] = serde_json::Value::String(endpoint);
    }
    Some(identity_digest(value))
}

/// The endpoint a WebDAV config opens now, when it is not the one the same
/// config opened before a port written inside the server field or the port
/// field of a server URL with a scheme was honored
/// (`WebDavConfig::opened_url_before_written_port`); `None` when both reach
/// the same endpoint (compared as normalized URLs, so `https://h:443/x` and
/// `https://h/x` agree), for every other provider, and for a config the
/// builder refuses. A `None` leaves the target key as every earlier build
/// computed it, so a profile that opens the same collection keeps its sync
/// history; a `Some` is hashed into the key, so a history made in another
/// collection is no baseline (review on #1712, round 13).
fn webdav_endpoint_binding(config: &ProviderConfig) -> Option<String> {
    if config.provider_type != ProviderType::WebDav {
        return None;
    }
    let opened = crate::providers::types::WebDavConfig::opened_url(config).ok()?;
    let normalized = |url: &str| url::Url::parse(url).ok().map(|url| url.to_string());
    let before = crate::providers::types::WebDavConfig::opened_url_before_written_port(config)
        .ok()
        .and_then(|before| normalized(&before));
    match (before, normalized(&opened)) {
        (Some(before), Some(now)) if before == now => None,
        _ => Some(opened),
    }
}

/// The target a GUI connection addresses, as the digest a page-saved sync
/// index records (`SyncIndex::target_identity`): the same selectors as
/// [`resolved_target_identity`], the account the provider reports, and what
/// decides the names the run sees through a crypt overlay (`overlay`, see
/// `OverlayKeys::naming_fingerprint`). A provider installed without a config
/// (the OAuth ones) is its type, account and OAuth client id; with no account either, there is
/// nothing that tells one sign-in from another, and `None` is returned: the
/// caller gives such a connection an identity of its own, never reused. Never
/// secret: no password or token is part of it.
///
/// The folder the connection opened is part of it only where it decides what a
/// path names ([`SyncTarget`](crate::sync::SyncTarget)).
pub(crate) fn gui_sync_target(
    config: Option<&ProviderConfig>,
    provider_type: ProviderType,
    account: Option<&str>,
    oauth_client: Option<&str>,
    overlay: &serde_json::Value,
) -> Option<crate::sync::SyncTarget> {
    let account = account.filter(|value| !value.trim().is_empty());
    let oauth_client = oauth_client.filter(|value| !value.trim().is_empty());
    let value = match config {
        Some(config) => {
            let (principal, options) = target_selectors(config);
            let mut value = serde_json::json!({
                "surface": "gui-v1", "protocol": config.provider_type.to_string(), "host": config.host,
                "port": config.port.unwrap_or(config.provider_type.default_port()),
                "principal": principal, "account": account, "root": config.initial_path,
                "options": options, "overlay": overlay,
            });
            // A WebDAV profile that now opens another endpoint than before a
            // port written in its server field was honored is another target:
            // the history of the old collection is no baseline for it.
            if let Some(endpoint) = webdav_endpoint_binding(config) {
                value["endpoint"] = serde_json::Value::String(endpoint);
            }
            value
        }
        // The OAuth app is part of the target: an app limited to its own
        // folder (Dropbox, Yandex "app folder") sees another root of the
        // same account. Its public client id, never the secret.
        None => serde_json::json!({
            "surface": "gui-v1", "protocol": provider_type.to_string(),
            "account": account?, "client": oauth_client, "overlay": overlay,
        }),
    };
    let starts = config.map(profile_start_forms).unwrap_or_default();
    Some(crate::sync::SyncTarget::of_connection(
        value,
        config.map_or(provider_type, |config| config.provider_type),
        starts,
    ))
}

/// The start folder of the profile a GUI connection was made from, as saved
/// and as a connect opens it, with its `{username}` filled.
fn profile_start_forms(config: &ProviderConfig) -> Vec<String> {
    let Some(start) = config.extra.get("profile_start") else {
        return Vec::new();
    };
    let username = config.username.as_deref().unwrap_or("");
    let filled = crate::connection_manifest::expand_username_in_path(start, username).ok();
    std::iter::once(start.clone()).chain(filled).collect()
}

/// [`gui_sync_target`] as the identity of the connection itself.
#[cfg(test)]
pub(crate) fn gui_target_identity(
    config: Option<&ProviderConfig>,
    provider_type: ProviderType,
    account: Option<&str>,
    oauth_client: Option<&str>,
    overlay: &serde_json::Value,
) -> Option<String> {
    gui_sync_target(config, provider_type, account, oauth_client, overlay)
        .map(|target| target.connection().to_string())
}

/// The target of a legacy FTP connection (`connect_ftp`), which has no
/// provider config: the server as typed (host and port) and the login.
pub(crate) fn legacy_ftp_target_identity(server: &str, username: &str) -> String {
    format!(
        "target-v1:{}",
        identity_digest(serde_json::json!({
            "surface": "gui-v1", "protocol": "ftp-legacy",
            "server": server.trim().to_ascii_lowercase(), "principal": username,
        }))
    )
}

/// The login or namespace selector a builder consumes, and the options that
/// can change the addressed namespace.
fn target_selectors(
    config: &ProviderConfig,
) -> (Option<&str>, std::collections::BTreeMap<&str, &str>) {
    let username = config
        .username
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    // These are the actual login or namespace selectors consumed by each builder,
    // not the display username (token/bridge profiles may carry a placeholder).
    let principal = match config.provider_type {
        ProviderType::Ftp
        | ProviderType::Ftps
        | ProviderType::Sftp
        | ProviderType::Scp
        | ProviderType::WebDav
        | ProviderType::S3
        | ProviderType::Azure
        | ProviderType::Mega
        | ProviderType::Filen
        | ProviderType::Backblaze => username,
        ProviderType::Uploadcare => config
            .extra
            .get("public_key")
            .map(String::as_str)
            .or(username),
        ProviderType::KDrive => config.extra.get("drive_id").map(String::as_str),
        _ => None,
    }
    .filter(|value| !value.trim().is_empty());
    let mut options: std::collections::BTreeMap<_, _> = config
        .extra
        .iter()
        // Only selectors that can change the addressed namespace belong here.
        // Retry/session/TLS behavior and one-time authentication inputs do not.
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "endpoint"
                    | "bucket"
                    | "region"
                    | "container"
                    | "account_name"
                    | "drive_id"
                    | "device"
                    | "mountpoint"
                    | "root_folder_id"
                    | "cloud_name"
                    | "project_id"
                    | "tenant_id"
                    | "role_arn"
                    | "public_key"
                    | "space_id"
                    | "library_id"
                    // GitHub and GitLab: the branch is the tree read.
                    | "branch"
                    // ImageKit: the URL endpoint id is the media library.
                    | "imagekit_id"
                    // AeroShare: the shared drive and its replica folder.
                    | "peer_namespace"
                    | "peer_local_folder"
                    // An OAuth app limited to its own folder (Dropbox or
                    // Yandex "app folder") sees another root of the same
                    // account: the app is part of the target. Never the secret.
                    | "client_id"
                    | "app_key"
            )
        })
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    if let Some(region) = config.extra.get(S3_TARGET_REGION_META_KEY) {
        if region.is_empty() {
            options.remove("region");
        } else {
            options.insert("region", region);
        }
    }
    // Dosya: the workspace is the tree read, under one name whichever option
    // carries it, so one workspace is one target.
    if config.provider_type == ProviderType::Dosya {
        options.remove("bucket");
        if let Some(workspace) = crate::providers::dosya::workspace_option(&config.extra) {
            options.insert("workspace_id", workspace);
        }
    }
    (principal, options)
}

/// Canonical mapping options, excluding UI-only fields and explicit defaults.
fn overlay_identity(binding: &serde_json::Value) -> serde_json::Value {
    if binding.get("enabled").and_then(serde_json::Value::as_bool) != Some(true) {
        return serde_json::Value::Null;
    }
    let mut identity = serde_json::json!({
        "enabled":true,
        "kind": binding.get("kind").and_then(serde_json::Value::as_str).unwrap_or(crate::crypt_overlay_provider::DEFAULT_OVERLAY_KIND),
        "remoteScope":binding.get("remoteScope").and_then(serde_json::Value::as_str).unwrap_or(""),
        "filenameEncryption":binding.get("filenameEncryption").and_then(serde_json::Value::as_str).unwrap_or("standard"),
        "directoryNameEncryption":binding.get("directoryNameEncryption").and_then(serde_json::Value::as_bool).unwrap_or(true),
        "withHeader":binding.get("withHeader").and_then(serde_json::Value::as_bool).unwrap_or(false),
        "useDefaultSalt":binding.get("useDefaultSalt").and_then(serde_json::Value::as_bool).unwrap_or(false),
    });
    // Only where the identity's root does not already hold the overlay's
    // folder (`identity_overlay_binding`): every other identity stays as it was.
    if let Some(anchor) = binding
        .get(IDENTITY_ANCHOR_KEY)
        .and_then(serde_json::Value::as_str)
    {
        identity["anchor"] = serde_json::Value::String(anchor.to_string());
    }
    identity
}

fn overlay_binding(profile: Option<&serde_json::Value>) -> serde_json::Value {
    profile
        .and_then(|profile| profile.get("aeroCryptOverlay"))
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

/// Key of the overlay's anchor in the binding the identity is built from
/// (never in the binding the overlay is built with).
const IDENTITY_ANCHOR_KEY: &str = "identityAnchor";

/// The overlay binding as the identity reads it. With no `remoteScope` the
/// overlay sits at the starting folder as written (`profile_overlay_scope`),
/// edge spaces included, while an identity whose remote folder does not
/// depend on the root keeps the root trimmed (`identity_root`): `/reports `
/// and `/reports` were one identity for two encrypted folders. Only there,
/// the anchor joins the identity, so every profile whose two spellings agree
/// keeps its identity, and only an overlay profile with a padded root gets a
/// new one, once.
fn identity_overlay_binding(
    profile: Option<&serde_json::Value>,
    remote_folder: &str,
    binding: &serde_json::Value,
) -> serde_json::Value {
    let mut binding = binding.clone();
    let Some(profile) = profile else {
        return binding;
    };
    let enabled = binding.get("enabled").and_then(serde_json::Value::as_bool) == Some(true);
    let scoped = binding
        .get("remoteScope")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|scope| !scope.is_empty());
    if enabled && !scoped && remote_folder_is_root_independent(remote_folder, profile) {
        let anchor = crate::crypt_overlay_provider::profile_overlay_scope(profile);
        if anchor.trim() != anchor {
            binding[IDENTITY_ANCHOR_KEY] = serde_json::Value::String(anchor);
        }
    }
    binding
}

/// Recheck overlay selection around composition so a profile edit cannot mix a new binding with an old connection.
/// `account` is the one the connection began with (`OpenedCloudProvider::account`).
pub(crate) fn current_overlay_binding(
    config: &CloudConfig,
    store: &credential_store::CredentialStore,
    account: Option<i64>,
) -> Result<serde_json::Value, String> {
    Ok(overlay_binding(
        saved_profile(store, config, account)?.as_ref(),
    ))
}

pub(crate) async fn create_cloud_connection(
    config: &CloudConfig,
) -> Result<OpenedCloudProvider, String> {
    // The profile, its credentials and its tokens are separate reads, and
    // most of them resolve the active account on their own. The account is
    // captured before the first read and compared once the provider is
    // connected: a switch, lock or unlock in between refuses the connection.
    let account =
        crate::credential_store::off_async_worker(crate::user_partitions::gui_account_snapshot)?;
    // The reads below see the captured account (`recheck_connecting_account`).
    // No active account when it began: the legacy owner only, never an
    // account activated while it reads (T9).
    let reads = Some(
        account
            .user
            .unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT),
    );
    let store = credential_store::CredentialStore::from_cache();
    // The profile is one of the account the config belongs to: under another
    // one the same name may be another server.
    crate::credential_store::off_async_worker(|| {
        crate::cloud_account::refuse_another_account(store.as_ref(), config, account.user)
    })?;
    let config = connecting_config(store.as_ref(), config, reads);
    let mut opened = CONNECTING_ACCOUNT
        .scope(account.clone(), open_cloud_connection(&config, reads))
        .await?;
    if let Err(error) = crate::credential_store::off_async_worker(|| account_unchanged(&account)) {
        let _ = opened.provider.disconnect().await;
        return Err(error);
    }
    opened.account = Some(account);
    Ok(opened)
}

/// The config a connection for the account `reads` is built from: its
/// protocol is the one that account's saved profile speaks, read as the
/// builder then reads the profile, the credentials and the endpoint. The
/// protocol is a read made for the connection like the others, so a caller's
/// earlier [`apply_saved_profile_protocol`] (made before the capture, on the
/// active account) is only a hint this overrides, and a switch before the
/// capture gives a connection wholly the new account's. `config.protocol_type`
/// is kept when the account's profile names none (a legacy config, a locked
/// vault).
pub(crate) fn connecting_config(
    store: Option<&credential_store::CredentialStore>,
    config: &CloudConfig,
    reads: Option<i64>,
) -> CloudConfig {
    let mut connecting = config.clone();
    if let Some(protocol) = store.and_then(|store| saved_profile_protocol_for(store, config, reads))
    {
        connecting.protocol_type = protocol;
    }
    connecting
}

/// The endpoint a direct-auth connection for `reads` is built for, from
/// [`connecting_config`] through the reads [`create_via_factory`] makes, for
/// a test that compares it with the saved entries without connecting. Its
/// one caller runs on Linux only (its scratch config moves the data root
/// through `XDG_CONFIG_HOME`), so it is built there only.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn connecting_endpoint(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
    reads: Option<i64>,
) -> Option<String> {
    let connecting = connecting_config(Some(store), config, reads);
    let provider_type = direct_provider_type(&connecting.protocol_type)?;
    let (_, provider_config) =
        direct_provider_config(store, &connecting, provider_type, reads).ok()?;
    Some(endpoint_fingerprint(&provider_config))
}

#[cfg(test)]
thread_local! {
    /// A test's action between the profile read and the credential read of
    /// `create_via_factory` (an account switch there, T9).
    static BETWEEN_PROFILE_AND_CREDENTIAL_READS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

tokio::task_local! {
    /// The account a `create_cloud_connection` began with, for the reads it
    /// makes before it connects.
    static CONNECTING_ACCOUNT: crate::user_partitions::GuiAccountSnapshot;
}

/// After the profile and its credentials were read and before anything is
/// sent to a host: the account the connection began with must still be the
/// active one, so credentials read across a switch never reach a server. The
/// snapshot carries the activation revision and the session generation, so a
/// switch away and back (A, B, A) is a change too. Outside a
/// `create_cloud_connection` there is nothing captured to compare.
async fn recheck_connecting_account() -> Result<(), String> {
    let Ok(captured) = CONNECTING_ACCOUNT.try_with(Clone::clone) else {
        return Ok(());
    };
    crate::credential_store::off_async_worker(move || account_unchanged(&captured))
}

/// [`account_unchanged`] against a given check of the current account.
fn account_still(
    captured: &crate::user_partitions::GuiAccountSnapshot,
    holds: impl FnOnce(&crate::user_partitions::GuiAccountSnapshot) -> Result<bool, String>,
) -> Result<(), String> {
    if !holds(captured)? {
        return Err("The active account changed while connecting; retry the cycle".to_string());
    }
    Ok(())
}

/// Whether the active account is still the one `captured` describes: the same
/// user, activation, key revision and session. A change of its own password
/// keeps it the same.
pub(crate) fn account_unchanged(
    captured: &crate::user_partitions::GuiAccountSnapshot,
) -> Result<(), String> {
    account_still(captured, crate::user_partitions::gui_account_holds)
}

async fn open_cloud_connection(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    if let Some(provider_type) = direct_provider_type(&config.protocol_type) {
        return create_via_factory(config, provider_type, account).await;
    }
    match config.protocol_type.as_str() {
        "yandexdisk" => create_yandex(config, account).await,

        // --- OAuth2 providers: direct instantiation ---
        "googledrive" => create_google_drive(config, account).await,
        "dropbox" => create_dropbox(config, account).await,
        "onedrive" => create_onedrive(config, account).await,
        "box" => create_box(config, account).await,
        "pcloud" => create_pcloud(config, account).await,
        "zohoworkdrive" => create_zoho(config, account).await,

        // --- OAuth1 provider ---
        "fourshared" => create_fourshared(config, account).await,

        other => Err(format!("Unsupported protocol for AeroCloud: {}", other)),
    }
}

/// The direct-auth providers, which connect through `ProviderFactory` with
/// the saved profile's host, user and options.
fn direct_provider_type(protocol: &str) -> Option<ProviderType> {
    Some(match protocol {
        "ftp" => ProviderType::Ftp,
        "ftps" => ProviderType::Ftps,
        "sftp" => ProviderType::Sftp,
        "scp" => ProviderType::Scp,
        "webdav" => ProviderType::WebDav,
        "s3" => ProviderType::S3,
        "azure" => ProviderType::Azure,
        "mega" => ProviderType::Mega,
        "proton" | "protondrive" => ProviderType::Proton,
        "filen" => ProviderType::Filen,
        "internxt" => ProviderType::Internxt,
        "kdrive" => ProviderType::KDrive,
        "jottacloud" => ProviderType::Jottacloud,
        "filelu" => ProviderType::FileLu,
        "koofr" => ProviderType::Koofr,
        "twake" => ProviderType::Twake,
        "opendrive" => ProviderType::OpenDrive,
        "imagekit" => ProviderType::ImageKit,
        "uploadcare" => ProviderType::Uploadcare,
        "cloudinary" => ProviderType::Cloudinary,
        "dosya" => ProviderType::Dosya,
        "backblaze" | "b2" | "backblazeb2" => ProviderType::Backblaze,
        _ => return None,
    })
}

// ── Direct auth providers ──────────────────────────────────────────

/// Connection credentials for a StorageProvider as AeroCloud stores them.
#[derive(serde::Deserialize)]
struct SavedCreds {
    #[serde(default)]
    server: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

/// The saved profile an AeroCloud config names (by id, or by exact name for a
/// legacy config): the selection the crypt overlay stack makes, so the
/// connection and the encryption binding of a sync always come from the same
/// profile. The list is `account`'s, the account the connection began with,
/// whichever is active when it is read (`None`: no account, the active list).
fn saved_profile(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<Option<serde_json::Value>, String> {
    let has_id = config
        .server_profile_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty());
    if !has_id && config.server_profile.is_empty() {
        return Ok(None);
    }
    if !crate::cloud_account::reads_for(config.account.as_deref(), account)? {
        return Err(crate::cloud_account::ANOTHER_ACCOUNT.to_string());
    }
    let profiles = crate::user_partitions::mcp_list_server_profiles(store, account)?;
    Ok(crate::crypt_overlay_provider::select_aerocloud_profile(
        &profiles,
        config.server_profile_id.as_deref(),
        &config.server_profile,
    )
    .cloned())
}

/// The protocol the saved profile `config` selects speaks, selected as the
/// connection selects it; `None` when it names no saved profile or the list
/// cannot be read. A config or a pair saved without the vault (`aerocloud set
/// --profile`, `aerocloud pair add`, a pair added before its profile was
/// chosen) stores the default `"ftp"`, so every reader that connects, and
/// every check that compares with a connection, takes the protocol from here.
///
/// Read on the active account's list: it runs before a connection captures
/// its account, to pick the builder. That is safe without the capture: the
/// builder reads the profile again for the captured account
/// ([`direct_provider_config`]), and a switch in between is refused by
/// [`recheck_connecting_account`] or [`account_unchanged`] before anything
/// is written.
pub fn saved_profile_protocol(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
) -> Option<String> {
    saved_profile_protocol_for(store, config, None)
}

/// [`saved_profile_protocol`] on `account`'s list (`None`: the active one).
fn saved_profile_protocol_for(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
    account: Option<i64>,
) -> Option<String> {
    saved_profile(store, config, account)
        .ok()
        .flatten()?
        .get("protocol")?
        .as_str()
        .map(str::to_string)
}

/// Set `config.protocol_type` to [`saved_profile_protocol`], when there is
/// one.
pub fn apply_saved_profile_protocol(
    store: &credential_store::CredentialStore,
    config: &mut CloudConfig,
) {
    if let Some(protocol) = saved_profile_protocol(store, config) {
        config.protocol_type = protocol;
    }
}

/// [`apply_saved_profile_protocol`] for a folder pair, which selects its
/// profile by name.
pub fn apply_saved_profile_protocol_to_pair(
    store: &credential_store::CredentialStore,
    pair: &mut crate::cloud_pairs::CloudPathPair,
) {
    if let Some(protocol) = saved_profile_protocol(store, &pair.to_cloud_config()) {
        pair.protocol_type = protocol;
    }
}

/// The id of the saved profile an AeroCloud config names, selected as the
/// connection selects it; `None` when it names none.
pub(crate) fn aerocloud_profile_id(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
) -> Result<Option<String>, String> {
    Ok(saved_profile(store, config, None)?
        .as_ref()
        .and_then(|profile| profile.get("id"))
        .and_then(|id| id.as_str())
        .map(str::to_string))
}

/// Record in `config.resolved_profile_id` the saved profile its reference
/// selects in `store`, as the background worker reads a config to sync, so
/// [`crate::cloud_scan_schedule::pair_key`] names the key the scheduler
/// keeps it under. A config already resolved (by the connect, from the
/// profile it used) keeps its id; without a store nothing is resolved.
pub(crate) fn resolve_scheduler_profile(
    store: Option<&credential_store::CredentialStore>,
    config: &mut CloudConfig,
) {
    if config.resolved_profile_id.is_some() {
        return;
    }
    if let Some(store) = store {
        config.resolved_profile_id = aerocloud_profile_id(store, config).ok().flatten();
    }
}

/// The folder a saved profile opens in, which is the root AeroCloud works in:
/// the profile's starting folder with the `{username}` template some WebDAV
/// presets keep in it resolved, `/` when it has none. AeroCloud connects
/// there, as every other surface opens the profile, so a crypt overlay bound
/// to the profile anchors where it always does, and the sync creates the
/// remote folder (which may not exist yet) inside it. On SFTP, SCP, FTP and
/// FTPS a relative folder is under the login folder (`~/docs`), where the
/// connect opens it: entered again as `docs`, the root became `docs/docs`.
/// The root is also in the target identity, so a config made when `docs`
/// read from the root starts a fresh index instead of reading the old
/// folder's state against another folder. A starting folder the user name
/// cannot fill is refused (`filled_starting_folder`). The hosted Nextcloud
/// WebDAV root reads as `/`, by the rule every surface reads the start folder
/// and the overlay anchor with (`profile_loader::start_and_scope`): on a
/// profile URL that already ends in that root, the root as written doubled
/// it in every request. The identity keeps the folder as saved
/// (`identity_root`), so no index of such a profile starts over, except
/// where the Jianguoyun `dav` probe answer moves the data path between two
/// folders: there the identity names the settled root.
pub(crate) fn profile_root(profile: &serde_json::Value) -> Result<String, String> {
    // No trim: the session opens the space as part of the folder name
    // (#1523, `549820d79`; #1449), so `" /var/www "` is a different folder
    // than `"/var/www"`, and the overlay anchor reads it the same way
    // (`profile_overlay_scope`). Trimming here named a folder the connect
    // never opened.
    let folder = filled_starting_folder(profile)?;
    Ok(placed_root(&settled_start(profile, &folder), profile))
}

/// The folder `start_and_scope` gives the profile's filled start folder,
/// with the profile's keep-written answer (`keeps_written_start`): the root
/// the connect opens (`profile_root`) and the one the identity names where
/// the data path follows it (`identity_root`). The Jianguoyun `dav` probe
/// answer moves it between `/` and `/dav/`.
fn settled_start(profile: &serde_json::Value, folder: &str) -> String {
    let text = |key: &str| profile.get(key).and_then(|v| v.as_str()).unwrap_or("");
    crate::profile_loader::start_and_scope(
        folder,
        "",
        text("providerId"),
        text("username"),
        text("host"),
        crate::jianguoyun_dav_folder::keeps_written_start(profile),
    )
    .start
}

/// The root an AeroCloud identity carries where the session placed no
/// login-relative root (`enter_profile_root` names that one by its absolute
/// path). The identity follows the data path. The sync enters the root, then
/// `cd`s into the config's `remote_folder`. When that folder does not depend
/// on the root (absolute, or under the login folder on a login-relative
/// protocol), the data path never moved with the root, so the identity keeps
/// the form every existing index was made with (filled, trimmed, placed, as
/// `profile_root` read it before it took the folder as written): a folder
/// with edge spaces does not re-index. When the folder is opened under the
/// root (relative or blank), the data path is the literal root plus that
/// folder, so the identity carries the literal root: a root that changes by
/// one space is another folder, and a baseline made for one must never plan
/// against the other. Pinned by `identity_root_follows_the_data_path`.
fn identity_root(profile: &serde_json::Value, remote_folder: &str) -> Result<String, String> {
    let folder = filled_starting_folder(profile)?;
    // The identity keeps the folder as saved (#1628), so an index made
    // before the start-folder rule does not start over. The one exception is
    // an old-preset Jianguoyun profile the `dav` probe applies to
    // (`jianguoyun_dav_folder::needs_probe`): its answer moves the data path
    // between `/` and `/dav/`, so the identity names the settled root
    // (`settled_start`, as `profile_root` reads it) and a baseline made for
    // one folder is never planned against the other.
    let probed = crate::jianguoyun_dav_folder::needs_probe(profile);
    let start = if probed {
        settled_start(profile, &folder)
    } else {
        folder
    };
    let root = if remote_folder_is_root_independent(remote_folder, profile) {
        placed_root(start.trim(), profile)
    } else {
        placed_root(&start, profile)
    };
    // Before the probe such a profile opened the account root under the
    // identity of the written `/dav/`; with a "present" answer it opens the
    // real `dav` folder, whose plain root would be that same `/dav/`. The
    // mark keeps every probed identity apart from those earlier ones, so a
    // baseline made for the account root never plans the `dav` folder.
    Ok(if probed {
        format!("{root}{SETTLED_DAV_IDENTITY_MARK}")
    } else {
        root
    })
}

/// Where a saved profile the Jianguoyun `dav` probe applies to
/// (`jianguoyun_dav_folder::needs_probe`) opens: the folder its settled
/// answer opens (`settled_start`, as `profile_root` reads it), and the one it
/// opened before the probe existed, with no answer stored. `None` for any
/// other profile, and for one whose start folder cannot be filled (its
/// connect is refused first).
fn dav_folder_target(profile: &serde_json::Value) -> Option<crate::sync::DavFolderTarget> {
    if !crate::jianguoyun_dav_folder::needs_probe(profile) {
        return None;
    }
    let folder = filled_starting_folder(profile).ok()?;
    let mut unanswered = profile.clone();
    if let Some(fields) = unanswered.as_object_mut() {
        fields.remove(crate::jianguoyun_dav_folder::FIELD);
    }
    Some(crate::sync::DavFolderTarget {
        opened: settled_start(profile, &folder),
        before_probe: settled_start(&unanswered, &folder),
    })
}

/// The saved profile as the login a connection actually authenticates with
/// may read it (review on #1712): the stored Jianguoyun `dav` answer belongs
/// to the account the profile names, so when the effective login (the
/// username of the structured credential, `profile_creds`) differs from the
/// profile's `username`, the answer is dropped and every placement,
/// identity and history rule reads the profile as if no answer had been
/// stored (the account root a plain legacy profile opened before the probe
/// existed). A matching login keeps the answer untouched.
fn profile_with_answer_for_login(
    profile: &serde_json::Value,
    effective_login: &str,
) -> serde_json::Value {
    let saved = profile
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if saved == effective_login {
        return profile.clone();
    }
    let mut adjusted = profile.clone();
    if let Some(fields) = adjusted.as_object_mut() {
        fields.remove(crate::jianguoyun_dav_folder::FIELD);
    }
    adjusted
}

/// The saved profile as a connection to `config`'s endpoint may read it: a
/// stored Jianguoyun `dav` answer is kept only when `config` opens the
/// endpoint the profile names (`jianguoyun_dav_folder::answers_for_config`,
/// after every override of the connection), else it is dropped like the
/// answer of another login ([`profile_with_answer_for_login`]).
fn profile_with_answer_for_endpoint(
    mut profile: serde_json::Value,
    config: &ProviderConfig,
) -> serde_json::Value {
    if profile.get(crate::jianguoyun_dav_folder::FIELD).is_some()
        && !crate::jianguoyun_dav_folder::answers_for_config(&profile, config)
    {
        if let Some(fields) = profile.as_object_mut() {
            fields.remove(crate::jianguoyun_dav_folder::FIELD);
        }
    }
    profile
}

/// The Jianguoyun folder binding of a GUI provider connection, captured once
/// when the connection is installed and kept with it (review on #1712). The
/// history a GUI run reads and publishes belongs to the folder the connection
/// opened, which no later change of the saved profile moves: an auto-lock that
/// empties the vault cache, a profile list that cannot be read, or an overwrite
/// that changes only the start folder all leave the open connection where it
/// was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GuiDavFolder {
    /// Not an old-preset Jianguoyun profile (any other protocol, a quick
    /// connect with no saved profile): its history carries no folder binding.
    Unbound,
    /// The folder the connection opened, and the one the profile opened
    /// before the probe existed, as [`dav_folder_target`] spells them.
    Bound(crate::sync::DavFolderTarget),
    /// A saved WebDAV profile whose binding could not be read when the
    /// connection was installed. Its history is neither read nor published.
    Unknown,
}

/// Refusal of a GUI history read or save whose folder binding is unknown. It
/// names no path.
pub(crate) const GUI_DAV_FOLDER_UNKNOWN: &str =
    "The folder this connection opened could not be confirmed. Reconnect and sync again";

impl GuiDavFolder {
    /// The binding a GUI index save records ([`crate::sync::SyncIndex::dav_folder`]).
    pub(crate) fn recorded(&self) -> Result<Option<String>, String> {
        match self {
            Self::Unbound => Ok(None),
            Self::Bound(target) => Ok(Some(target.opened.clone())),
            Self::Unknown => Err(GUI_DAV_FOLDER_UNKNOWN.to_string()),
        }
    }

    /// The folder a GUI history read filters against
    /// ([`crate::sync::bind_index_to_dav_folder`]).
    pub(crate) fn current(&self) -> Result<Option<&crate::sync::DavFolderTarget>, String> {
        match self {
            Self::Unbound => Ok(None),
            Self::Bound(target) => Ok(Some(target)),
            Self::Unknown => Err(GUI_DAV_FOLDER_UNKNOWN.to_string()),
        }
    }
}

/// [`GuiDavFolder`] of a connection about to be installed with `config` for
/// the saved profile `profile_id` of the account `user`. Reads the profile
/// list, so it runs off the async workers.
pub(crate) fn gui_dav_folder_at_connect(
    config: Option<&ProviderConfig>,
    profile_id: Option<&str>,
    user: Option<i64>,
) -> GuiDavFolder {
    gui_dav_folder_from(config, profile_id, || {
        let store = credential_store::CredentialStore::from_cache()
            .ok_or_else(|| "vault not open".to_string())?;
        crate::user_partitions::mcp_list_server_profiles(&store, user)
    })
}

/// [`gui_dav_folder_at_connect`] over a profile list reader. Only a saved
/// WebDAV profile reads it; a read that fails, or a list that does not hold
/// the profile, leaves the binding unknown rather than unbound.
pub(crate) fn gui_dav_folder_from(
    config: Option<&ProviderConfig>,
    profile_id: Option<&str>,
    profiles: impl FnOnce() -> Result<Vec<serde_json::Value>, String>,
) -> GuiDavFolder {
    let Some(config) = config else {
        return GuiDavFolder::Unbound;
    };
    if config.provider_type != ProviderType::WebDav {
        return GuiDavFolder::Unbound;
    }
    let Some(id) = profile_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return GuiDavFolder::Unbound;
    };
    let Ok(profiles) = profiles() else {
        return GuiDavFolder::Unknown;
    };
    let Some(profile) = profiles
        .iter()
        .find(|candidate| candidate.get("id").and_then(|v| v.as_str()) == Some(id))
    else {
        return GuiDavFolder::Unknown;
    };
    if !crate::jianguoyun_dav_folder::needs_probe(profile) {
        // A Jianguoyun profile read here after the connection opened can name
        // another folder than the one its connect read: an overwrite that
        // moved it from `/dav/` to `/photos` during the connect leaves a
        // profile the probe rule no longer matches, for a connection that
        // opened `/dav/`. Its history is unbound only when the profile still
        // names the start folder that connect read (`profile_start`, sent
        // apart from the folder it opens, which a restored tab sets to a
        // subfolder); otherwise the binding is unknown, so no history is
        // read or published under it (review on #1712, M02, D5). Both are
        // compared as the loader fills them (a `{username}` template, a
        // trailing slash). A connect that sent no start folder is compared
        // by the folder it opened.
        let username = profile
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let read_at_connect = config
            .extra
            .get("profile_start")
            .map(String::as_str)
            .or(config.initial_path.as_deref())
            .unwrap_or("");
        if profile.get("providerId").and_then(|v| v.as_str()) == Some("jianguoyun")
            && crate::jianguoyun_dav_folder::start_folder(profile)
                != crate::jianguoyun_dav_folder::filled_start_folder(read_at_connect, username)
        {
            return GuiDavFolder::Unknown;
        }
        return GuiDavFolder::Unbound;
    }
    match (
        dav_folder_target(profile),
        live_dav_folder(profile, config.initial_path.as_deref()),
    ) {
        (Some(target), Some(opened)) => GuiDavFolder::Bound(crate::sync::DavFolderTarget {
            opened,
            before_probe: target.before_probe,
        }),
        _ => GuiDavFolder::Unknown,
    }
}

/// Match the spelling used by `dav_folder_target`. An unset root opens the
/// account root. Keep an unexpected path distinct from both valid baselines.
fn live_dav_folder(profile: &serde_json::Value, live: Option<&str>) -> Option<String> {
    if !crate::jianguoyun_dav_folder::needs_probe(profile) {
        return None;
    }
    let written = filled_starting_folder(profile).ok()?;
    let live = live.unwrap_or("/");
    Some(match live.trim_end_matches('/') {
        "" => "/".to_string(),
        path if path == written.trim_end_matches('/') => written,
        _ => live.to_string(),
    })
}

/// Appended to the identity root of a profile the Jianguoyun `dav` probe
/// applies to ([`identity_root`]). Never a path: the identity root only
/// feeds the AeroCloud identity digest.
const SETTLED_DAV_IDENTITY_MARK: &str = "#jianguoyun-dav-settled";

/// Whether `remote_folder` names a folder the root does not place, as `cd`
/// resolves it after the root is entered: an absolute path, or on a
/// login-relative protocol (SFTP, SCP, FTP, FTPS) one under the login folder
/// (`~`, `~/...`). A blank folder is the root itself and any other relative
/// one is opened under it.
fn remote_folder_is_root_independent(remote_folder: &str, profile: &serde_json::Value) -> bool {
    // A folder the connect would refuse is read as depending on the root: its
    // identity keeps the literal root, and nothing is placed under it.
    if crate::util::path_location::location_problem(remote_folder).is_some() {
        return false;
    }
    let protocol = profile_protocol(profile);
    if remote_folder == "/" && SLASH_IS_THE_STARTING_FOLDER.contains(&protocol) {
        return false;
    }
    // WebDAV opens every absolute folder under its server root, the starting
    // folder as written (`WebDavProvider::resolve_root`): `/cloud/` under
    // `/reports` and under `/reports ` are two folders. Only without a root
    // (none, or `/`) does an absolute folder not move with it.
    if protocol == "webdav" && remote_folder.starts_with('/') {
        return profile_root(profile).is_ok_and(|root| root.is_empty() || root == "/");
    }
    remote_folder.starts_with('/')
        || (crate::crypt_overlay_provider::login_relative_protocol(protocol)
            && crate::crypt_overlay_provider::is_login_relative_scope(remote_folder))
}

/// The protocol a saved profile connects with; one saved without `protocol`
/// is FTP, the same default the connect path and `profile_protocol_class`
/// apply.
fn profile_protocol(profile: &serde_json::Value) -> &str {
    profile
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("ftp")
}

/// The protocols whose `/` is the profile's starting folder rather than the
/// top of the server, container or bucket. On S3 the starting folder is the
/// bucket prefix (`S3Config::prefix` is `initial_path`) and `/` reads that
/// prefix (`S3Provider::prefix_of`). On WebDAV the connect keeps the starting
/// folder, as written, as its server root (`WebDavProvider::connect`), and
/// `cd("/")` and `list("/")` both go there. On both, a remote folder of `/`
/// follows the root. Azure Blob reads `/` as the container root
/// (`AzureProvider::cd`), Swift as the container root (`SwiftProvider::cd`
/// joins an absolute path as given), B2 as the bucket root (`b2_key` of the
/// absolute path), Cloudinary and ImageKit as their top (`resolve_path`
/// keeps an absolute path), FTP, FTPS, SFTP and SCP as the server's `/`, and
/// every other provider as the account root (its connect only enters the
/// starting folder). Pinned by
/// `a_slash_remote_folder_follows_the_root_only_where_slash_is_the_starting_folder`
/// and, on the wire, `a_webdav_slash_lists_the_root_the_identity_names`.
const SLASH_IS_THE_STARTING_FOLDER: &[&str] = &["s3", "webdav"];

/// The starting folder with `{username}` filled: the user name exactly as
/// saved, as the connect sends it and `resolveUsernameTemplate` inserts it,
/// in one literal pass. A user name that cannot fill the template keeps it
/// as written, never a shorter path, and a folder still holding the
/// placeholder is refused: synced as is, it would be a server folder
/// literally named `{username}`.
fn filled_starting_folder(profile: &serde_json::Value) -> Result<String, String> {
    let username = profile
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let raw = profile
        .get("initialPath")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let folder = crate::connection_manifest::expand_username_in_path(raw, username)
        .unwrap_or_else(|_| raw.to_string());
    crate::connection_manifest::refuse_unresolved_username_template(&folder)?;
    Ok(folder)
}

/// A filled folder as the protocol opens it: a login-relative protocol
/// places a relative one under the login folder. Spaces alone are no folder
/// name: an all-blank starting folder is the server root, as the setup
/// wizard reads it (`profileRoot` and `aeroCloudBase` in
/// CloudSetupWizard.tsx), so the remote folder it saved against that root is
/// the one opened. Spaces around a name are kept.
fn placed_root(folder: &str, profile: &serde_json::Value) -> String {
    let under_login =
        crate::crypt_overlay_provider::login_relative_protocol(profile_protocol(profile));
    if folder.trim().is_empty() {
        "/".to_string()
    } else {
        crate::crypt_overlay_provider::login_relative_form(folder, under_login).into_owned()
    }
}

/// Open the profile root on a provider that connected at the account root
/// (the OAuth providers take no starting folder). A legacy config without a
/// saved profile has no root to open.
///
/// A `~/...` root names a folder under the login folder, which only the
/// connected session can place (`CWD ~` is not portable on FTP): it is
/// resolved first and the absolute folder entered. Returns that absolute
/// path when the root was login-relative, so the caller can put it in the
/// target identity; `None` otherwise.
async fn enter_profile_root(
    provider: &mut dyn StorageProvider,
    root: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(root) = root.filter(|root| *root != "/") else {
        return Ok(None);
    };
    let login_relative = crate::crypt_overlay_provider::is_login_relative_scope(root);
    if login_relative && opened_relative_to_login(provider) {
        let placed = provider
            .pwd()
            .await
            .map_err(|e| format!("Cannot open the profile's starting folder: {e}"))?;
        return Ok(Some(placed));
    }
    if login_relative && root.split('/').any(|segment| segment == "..") {
        // A profile may open `docs/../shared`, which the overlay scope rule
        // refuses: the session resolves it from the login folder, as the
        // connect does, and says where it landed.
        let placed = enter_login_relative_root_through_session(provider, root).await?;
        return Ok(Some(placed));
    }
    let (placed, placed_root) = if login_relative {
        let placed = crate::crypt_overlay_provider::resolve_home_scope(provider, root)
            .await?
            .ok_or_else(|| "Cannot resolve the profile's starting folder".to_string())?;
        (placed.clone(), Some(placed))
    } else {
        (root.to_string(), None)
    };
    provider
        .cd(&placed)
        .await
        .map_err(|e| format!("Cannot open the profile's starting folder: {e}"))?;
    Ok(placed_root)
}

/// An FTP session whose login folder is unknown (no post-login `PWD`, or a
/// Windows `C:\\Users\\u` one no absolute path extends) opened a `~/...`
/// start path relative to where the login left it, the only place FTP can
/// resolve it from (`place_initial_path`). The session already stands in that
/// folder and reports it; placing it again needs the login folder it lacks.
fn opened_relative_to_login(provider: &dyn StorageProvider) -> bool {
    provider.login_folder_hint().is_none()
        && matches!(
            provider.provider_type(),
            ProviderType::Ftp | ProviderType::Ftps
        )
}

/// Enter a login-relative root the server resolves itself: the login folder
/// first, then the rest of the root from there, then the folder the session
/// reports. FTP has no portable `~`, so its login folder is the one recorded
/// at connect, and an unknown one is refused rather than guessed.
async fn enter_login_relative_root_through_session(
    provider: &mut dyn StorageProvider,
    root: &str,
) -> Result<String, String> {
    let failed = |e: crate::providers::ProviderError| {
        format!("Cannot open the profile's starting folder: {e}")
    };
    let home = match provider.login_folder_hint() {
        Some(home) => home,
        None if matches!(
            provider.provider_type(),
            ProviderType::Ftp | ProviderType::Ftps
        ) =>
        {
            return Err(
                "Cannot open the profile's starting folder: the server did not report its login folder"
                    .to_string(),
            )
        }
        None => {
            provider.cd("~").await.map_err(failed)?;
            provider.pwd().await.map_err(failed)?
        }
    };
    provider.cd(&home).await.map_err(failed)?;
    // The rest after `~` as the connect's placement reads it: `~//docs`
    // left as `/docs` would be a folder at the server root.
    provider
        .cd(crate::util::path_location::login_relative_rest(root).unwrap_or(root))
        .await
        .map_err(failed)?;
    provider.pwd().await.map_err(failed)
}

/// Connection credentials of a saved profile: host and username from the
/// profile record, the password from the canonical `server_{id}` credential
/// (or a legacy inline password), the way the normal connect path reads them.
/// The credential is `account`'s, as the profile is (see [`saved_profile`]).
fn profile_creds(
    store: &credential_store::CredentialStore,
    profile: &serde_json::Value,
    account: Option<i64>,
) -> Result<SavedCreds, String> {
    let name = profile.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let id = profile
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("Profile '{}' has no id", name))?;
    let profile_username = profile
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // The vault credential may be the bare password or a structured blob
    // (username plus password, access token or API key), read the way the MCP
    // pool reads it; a legacy inline password is the fallback.
    let (username, password) = match account_credential(store, account, &format!("server_{}", id)) {
        Some(raw) => crate::profile_loader::parse_server_credential(&raw, profile_username),
        None => (
            profile_username.to_string(),
            profile
                .get("password")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        ),
    };
    let host = profile
        .get("server")
        .or_else(|| profile.get("host"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // Embed the profile port so the factory's split picks it up
    // ([`parse_server_field_for`]): a port the host field carries itself wins.
    let server = server_field_with_port(&host, profile.get("port").and_then(|v| v.as_u64()));
    Ok(SavedCreds {
        server,
        username,
        password,
    })
}

/// One credential of `account` (see [`saved_profile`]); with no account, the
/// active reader. Owner-aware: only the legacy owner falls back to the shared
/// vault, so an account whose partition lacks the row never borrows another
/// account's secret stored there under the same key. An unreadable
/// credential reads as absent, as before.
fn account_credential(
    store: &credential_store::CredentialStore,
    account: Option<i64>,
    credential_id: &str,
) -> Option<zeroize::Zeroizing<String>> {
    match account {
        Some(user) => crate::user_partitions::resolve_credential_for_user_owner_aware(
            store,
            user,
            credential_id,
        ),
        None => crate::user_partitions::resolve_active_credential(store, credential_id),
    }
    .ok()
    .flatten()
}

/// Provider options for an AeroCloud connection and the host to dial: the
/// saved profile's own (bucket, region, endpoint, container, key path, ...,
/// through the loader the MCP pool uses too), then the config's
/// `connection_params` on top. Only configs written by the old setup wizard
/// carry params, and for those an explicit value has always won. The profile
/// id is stamped last, so no param can point the per-profile token lookup at
/// another profile.
fn connection_extra(
    profile: Option<&serde_json::Value>,
    provider_type: ProviderType,
    host: &str,
    connection_params: &serde_json::Value,
) -> (HashMap<String, String>, String) {
    let (mut extra, host) = match profile {
        Some(profile) => {
            crate::profile_loader::profile_connection_extra(profile, provider_type, host)
        }
        None => (HashMap::new(), host.to_string()),
    };
    if let Some(obj) = connection_params.as_object() {
        for (k, v) in obj {
            let value = if let Some(s) = v.as_str() {
                s.to_string()
            } else if let Some(n) = v.as_u64() {
                n.to_string()
            } else if let Some(b) = v.as_bool() {
                b.to_string()
            } else {
                continue;
            };
            extra.insert(k.clone(), value);
        }
        if provider_type == ProviderType::S3 {
            // A param region does not win over the one the endpoint names:
            // the signature needs the endpoint's, as for a saved profile
            // (`apply_s3_profile_defaults`). The sync target keeps the
            // replaced one (`S3_TARGET_REGION_META_KEY`).
            let endpoint = extra
                .get("endpoint")
                .map(|endpoint| endpoint.trim())
                .filter(|endpoint| !endpoint.is_empty())
                .unwrap_or(&host);
            let provider_id = profile
                .and_then(|p| p.get("providerId"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(crate::connection_manifest::canonical_preset_id)
                .unwrap_or_else(|| crate::bridge_shared::map_s3_provider_from_endpoint(endpoint));
            if let Some(region) =
                crate::profile_loader::s3_region_from_endpoint(provider_id, endpoint)
            {
                let replaced = extra.insert("region".to_string(), region.clone());
                if replaced.as_deref() != Some(region.as_str()) {
                    extra.insert(
                        S3_TARGET_REGION_META_KEY.to_string(),
                        replaced.unwrap_or_default(),
                    );
                } else if obj.contains_key("region") {
                    // The param is what the target named, not the region of
                    // the profile below it.
                    extra.remove(S3_TARGET_REGION_META_KEY);
                }
            }
        }
    }
    if let Some(id) = profile
        .and_then(|p| p.get("id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra.insert("profile_id".to_string(), id.to_string());
    }
    (extra, host)
}

/// The settings a direct-auth connection is built from: the saved profile the
/// config names and the provider config made from it, as
/// [`create_via_factory`] connects with them.
fn direct_provider_config(
    store: &credential_store::CredentialStore,
    config: &CloudConfig,
    provider_type: ProviderType,
    account: Option<i64>,
) -> Result<(Option<serde_json::Value>, ProviderConfig), String> {
    // Profile and credential are both read for the account the connection
    // began with, so a switch between the two reads cannot pair one
    // account's host with another's password.
    let profile = saved_profile(store, config, account)?;
    #[cfg(test)]
    BETWEEN_PROFILE_AND_CREDENTIAL_READS.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    let mut creds = match &profile {
        Some(profile) => profile_creds(store, profile, account)?,
        // MUV-3: the per-user store first, then the legacy (dual-written) vault.
        None => {
            let json =
                account_credential(store, account, &format!("server_{}", config.server_profile))
                    .ok_or_else(|| {
                        format!("No credentials for profile '{}'", config.server_profile)
                    })?;
            serde_json::from_str::<SavedCreds>(&json)
                .map_err(|e| format!("Failed to parse credentials: {}", e))?
        }
    };
    if let Some(profile) = &profile {
        crate::profile_loader::apply_local_bridge_credential_defaults(
            profile.get("providerId").and_then(|v| v.as_str()),
            &mut creds.username,
            &mut creds.password,
        );
    }
    // One login's saved Jianguoyun `dav` answer never places another login:
    // every later read of this profile (root, identity, folder binding)
    // sees the answer only when the credential actually logs in as the
    // profile's user (review on #1712).
    let profile = profile.map(|profile| profile_with_answer_for_login(&profile, &creds.username));

    // Parse host and embedded port from server field
    // CloudPanel may save "host:port" or "host/path:port" concatenated
    let (parsed_host, embedded_port) = parse_server_field_for(provider_type, &creds.server);
    let (extra, host) = connection_extra(
        profile.as_ref(),
        provider_type,
        &parsed_host,
        &config.connection_params,
    );

    // Only the job can override a WebDAV server field. The merged options
    // can also contain a profile's options.port, even with no job params.
    let (host, port) = if provider_type == ProviderType::WebDav {
        let job_port = config
            .connection_params
            .get("port")
            .and_then(|value| match value {
                serde_json::Value::String(text) => text.parse::<u16>().ok(),
                _ => value.as_u64().and_then(|n| u16::try_from(n).ok()),
            });
        match job_port {
            Some(port) => (
                crate::util::endpoint::with_job_port(&host, port),
                Some(port),
            ),
            None => {
                // A server URL with a scheme is kept whole by
                // `server_field_with_port` and `parse_server_field_for`, so
                // the port field did not travel in `embedded_port`. Pass it
                // to `WebDavConfig` ONLY when it moves the URL `WebDavConfig`
                // opens compared to no port field: keeping `port: None` when
                // the endpoint is unchanged preserves the pre-PR
                // `resolved_target_identity` digest (cleanup receipts). The
                // rule is the one `opened_url` uses (`webdav_scheme_url`), so
                // this never introduces a second port rule. A port written in
                // the URL authority still wins there either way.
                let profile_port = profile
                    .as_ref()
                    .and_then(|p| p.get("port"))
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok());
                let moving_port = profile_port.filter(|p| {
                    if embedded_port.is_some() {
                        return false;
                    }
                    let Some((written, rest)) = host.trim().split_once("://") else {
                        return false;
                    };
                    let scheme = match written.to_ascii_lowercase().as_str() {
                        "http" | "webdav" | "dav" => "http",
                        "https" | "webdavs" | "davs" => "https",
                        _ => return false,
                    };
                    crate::util::endpoint::webdav_scheme_url(scheme, rest, Some(*p))
                        != crate::util::endpoint::webdav_scheme_url(scheme, rest, None)
                });
                (host, embedded_port.or(moving_port))
            }
        }
    } else {
        let port = extra
            .get("port")
            .and_then(|p| p.parse::<u16>().ok())
            .or(embedded_port);
        (host, port)
    };

    let mut provider_config = ProviderConfig {
        name: config.cloud_name.clone(),
        provider_type,
        host: host.clone(),
        port,
        username: Some(creds.username.clone()),
        password: Some(creds.password.clone()),
        initial_path: None,
        extra,
    };
    // The saved Jianguoyun `dav` answer is about the endpoint the profile
    // names: a job whose overrides (port, scheme, server) open another one
    // reads the profile as if no answer had been stored, for placement,
    // identity and history alike (review on #1712, I4341).
    let profile =
        profile.map(|profile| profile_with_answer_for_endpoint(profile, &provider_config));
    // A legacy config without a saved profile keeps starting in its
    // remote folder, as it always has.
    provider_config.initial_path = Some(
        profile
            .as_ref()
            .map(profile_root)
            .transpose()?
            .unwrap_or_else(|| config.remote_folder.clone()),
    );
    Ok((profile, provider_config))
}

/// Clear the secrets a provider config holds once the provider consumed it.
fn scrub_secrets(provider_config: &mut ProviderConfig) {
    // A3-05: Zeroize password after it has been consumed by the provider
    provider_config.zeroize_password();
    // A-L2: the SFTP key passphrase reaches `extra` from the profile options and
    // is NOT covered by `zeroize_password`, which only clears the password
    // field. Scrub it here so the "something you have" secret does not linger in
    // this config's memory after the provider has consumed it. `private_key_path`
    // is a filesystem path, not secret material, so it is left as-is.
    if let Some(passphrase) = provider_config.extra.get_mut("key_passphrase") {
        use zeroize::Zeroize;
        passphrase.zeroize();
    }
}

/// The remote folder of a config without a saved profile, taken out of the
/// start folder where the connect would refuse one that does not open: the
/// first pass creates that folder, so it may not be there yet.
fn start_folder_to_enter_later(
    profile: Option<&serde_json::Value>,
    provider_config: &mut ProviderConfig,
) -> Option<String> {
    let refused_when_missing = matches!(
        provider_config.provider_type,
        ProviderType::Koofr
            | ProviderType::DrimeCloud
            | ProviderType::KDrive
            | ProviderType::Internxt
            | ProviderType::FileLu
            | ProviderType::Dosya
    );
    if profile.is_some() || !refused_when_missing {
        return None;
    }
    provider_config.initial_path.take()
}

/// Connect a direct-auth provider for AeroCloud.
///
/// The saved profile the config names is the source of the connection: host,
/// user and password as the profile holds them now, and every provider option
/// it stores. The `server_{name}` blob the old setup wizard copied credentials
/// into is read only when no saved profile carries that name, which is the
/// case of a config set up with hand-typed credentials: preferring it would
/// keep connecting with a password changed since in the profile.
async fn create_via_factory(
    config: &CloudConfig,
    provider_type: ProviderType,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let store = credential_store::CredentialStore::from_cache()
        .ok_or_else(|| "Credential vault not open".to_string())?;
    let (profile, mut provider_config) =
        direct_provider_config(&store, config, provider_type, account)?;
    let host = provider_config.host.clone();
    let endpoint = endpoint_fingerprint(&provider_config);

    let binding = overlay_binding(profile.as_ref());
    // The profile and its credentials were two reads: refuse now, before any
    // connection, if the account changed between the first and this point.
    if let Err(error) = recheck_connecting_account().await {
        scrub_secrets(&mut provider_config);
        return Err(error);
    }
    let enter_later = start_folder_to_enter_later(profile.as_ref(), &mut provider_config);
    let mut provider = ProviderFactory::create(&provider_config)
        .map_err(|e| format!("Failed to create provider: {}", e))?;
    // Jottacloud reads and rotates its refresh chain during `connect`, after
    // the recheck above: bound here, both are the capturing account's.
    if let Some(jotta) = provider
        .as_any_mut()
        .downcast_mut::<crate::providers::jottacloud::JottacloudProvider>()
    {
        jotta.set_credential_user(account);
    }
    scrub_secrets(&mut provider_config);

    // The root is resolved before the connect: one that cannot be filled is
    // refused before any request.
    let root = profile.as_ref().map(profile_root).transpose()?;
    info!("AeroCloud: connecting via {:?} to {}", provider_type, host);

    provider
        .connect()
        .await
        .map_err(|e| format!("Connection failed: {}", e))?;
    if let Some(folder) = enter_later {
        // One that does not open yet is probed again, and made, by the pass.
        if let Err(e) = provider.cd(&folder).await {
            info!("AeroCloud: the remote folder did not open at connect: {e}");
        }
        provider_config.initial_path = Some(folder);
    }
    // Not every provider starts in `initial_path` (Filen opens at the account
    // root), so the root is entered explicitly, as the CLI does before it wraps
    // a crypt overlay: the overlay unlocks where the provider stands.
    let mut placed_root = None;
    if let Some(root) = &root {
        placed_root = enter_profile_root(&mut *provider, Some(root)).await?;
        // The identity names the folder the session actually opens: a `~/...`
        // root is placed first, so the digest carries the absolute path and a
        // config written against the `~` form starts a fresh index.
        if let Some(placed) = &placed_root {
            provider_config.initial_path = Some(placed.clone());
        }
    }
    // A legacy config without a saved profile starts in its remote folder,
    // which a `~/...` value places under the login folder: the identity names
    // the absolute folder the session opened, as for a profile root.
    if let Some(initial) = provider_config.initial_path.clone() {
        if crate::crypt_overlay_provider::is_login_relative_scope(&initial) {
            if opened_relative_to_login(&*provider) {
                provider_config.initial_path = Some(
                    provider
                        .pwd()
                        .await
                        .map_err(|e| format!("Cannot open the starting folder: {e}"))?,
                );
            } else if let Some(placed) =
                crate::crypt_overlay_provider::resolve_home_scope(&mut *provider, &initial).await?
            {
                provider_config.initial_path = Some(placed);
            }
        }
    }

    // Config identity is immutable here; authenticated identity further isolates API accounts.
    // Where the session placed no login-relative root, the config now only
    // feeds the identity, whose root keeps the form every existing index was
    // made with (`identity_root`); a placed root is named by its absolute path.
    if let (Some(profile), None) = (&profile, &placed_root) {
        provider_config.initial_path = Some(identity_root(profile, &config.remote_folder)?);
    }
    let identity = resolved_target_identity(
        &provider_config,
        &identity_overlay_binding(profile.as_ref(), &config.remote_folder, &binding),
        provider.durable_account_identity().as_deref(),
    );
    Ok(OpenedCloudProvider {
        provider,
        identity,
        overlay_binding: binding,
        account: None,
        profile_id: profile
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        endpoint: Some(endpoint),
        dav_folder: profile.as_ref().and_then(dav_folder_target),
    })
}

/// Yandex Disk profiles either authorize with OAuth, the tokens living in the
/// profile's slot where the connect path and the CLI read them, or carry a
/// token typed into the password field. The OAuth tokens win when the profile
/// has them; otherwise the typed token connects through the factory.
/// `account` is the one captured when the connection began.
async fn create_yandex(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    if let Some(store) = credential_store::CredentialStore::from_cache() {
        let profile = saved_profile(&store, config, account)?;
        let profile_id = profile
            .as_ref()
            .and_then(|p| p.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_default();
        if let Some(access_token) = yandex_oauth_access_token(account, &profile_id) {
            return open_yandex_oauth(
                YandexDiskProvider::new(access_token, None),
                &profile_id,
                profile.as_ref(),
                &config.remote_folder,
            )
            .await;
        }
    }
    create_via_factory(config, ProviderType::YandexDisk, account).await
}

/// The Yandex Disk OAuth access token of `profile_id`, read once on a manager
/// bound to `account`, so the answer is that account's even when another one
/// has been activated since. With no account to bind (`None`) the one read
/// resolves the active account itself. `None` when the profile has no id or
/// no token that read can return.
fn yandex_oauth_access_token(account: Option<i64>, profile_id: &str) -> Option<String> {
    if profile_id.is_empty() {
        return None;
    }
    OAuth2Manager::new()
        .with_credential_user(account)
        .load_tokens(OAuthProvider::YandexDisk, profile_id)
        .ok()
        .map(|tokens| tokens.access_token.clone())
}

/// The identity of a Yandex Disk AeroCloud target: the profile id, the root
/// in its identity form (`identity_root`, `None` without a profile), the account and the
/// overlay binding. Every existing config is matched by this digest, so its
/// inputs keep the exact form and serialization they had: the root is an
/// `Option<&str>`, as `profile.map(profile_root)` gave before the root could
/// be refused. Pinned by `yandex_identity_digest_is_unchanged_for_existing_configs`.
fn yandex_identity(
    profile_id: &str,
    root: Option<&str>,
    account: &str,
    binding: &serde_json::Value,
) -> String {
    identity_digest(serde_json::json!([
        "yandexdisk",
        profile_id,
        root,
        account,
        overlay_identity(binding)
    ]))
}

/// Finish both production OAuth-token connections and isolated provider probes.
async fn open_yandex_oauth(
    mut provider: YandexDiskProvider,
    profile_id: &str,
    profile: Option<&serde_json::Value>,
    remote_folder: &str,
) -> Result<OpenedCloudProvider, String> {
    let root = profile.map(profile_root).transpose()?;
    let identity_root = profile
        .map(|profile| identity_root(profile, remote_folder))
        .transpose()?;
    provider
        .connect()
        .await
        .map_err(|error| format!("Yandex Disk: {error}"))?;
    enter_profile_root(&mut provider, root.as_deref()).await?;
    let binding = overlay_binding(profile);
    let identity = provider
        .durable_account_identity()
        .filter(|account| !account.trim().is_empty())
        .map(|account| {
            let identity_binding = identity_overlay_binding(profile, remote_folder, &binding);
            yandex_identity(
                profile_id,
                identity_root.as_deref(),
                &account,
                &identity_binding,
            )
        });
    Ok(OpenedCloudProvider {
        provider: Box::new(provider),
        identity,
        overlay_binding: binding,
        account: None,
        profile_id: Some(profile_id.to_string()).filter(|id| !id.trim().is_empty()),
        endpoint: None,
        dav_folder: None,
    })
}

// ── OAuth providers ────────────────────────────────────────────────
//
// Each provider is bound to the account captured when the connection began,
// as the GUI connect binds it: its token reads then answer for that account,
// not for whichever one is active at the moment of each read.

fn get_param<'a>(config: &'a CloudConfig, key: &str) -> Result<&'a str, String> {
    config
        .connection_params
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("Missing '{}' in connection_params", key))
}

/// Whether `config` carries its own OAuth app, as the old setup wizard wrote
/// it: it connects with that one, and reads no saved profile ([`oauth_app`]).
pub(crate) fn carries_its_own_app(config: &CloudConfig) -> bool {
    [
        ("client_id", "client_secret"),
        ("consumer_key", "consumer_secret"),
    ]
    .iter()
    .any(|(id, secret)| get_param(config, id).is_ok() && get_param(config, secret).is_ok())
}

/// The OAuth app an AeroCloud config connects with and the profile whose
/// tokens it uses.
struct OAuthApp {
    overlay_binding: serde_json::Value,
    client_id: String,
    client_secret: String,
    /// Empty for a legacy config: the provider's singleton token slot.
    profile_id: String,
    /// The region the profile or the config names, if any.
    region: Option<String>,
    /// The profile root to open after connecting; `None` for a legacy config.
    root: Option<String>,
}

/// Resolve the OAuth app of a config. One written by the old setup wizard
/// carries its own app in `connection_params` (`id_key` / `secret_key`) and
/// authorized into the provider's singleton token slot; any other config takes
/// both from the saved profile it names, as a normal connect does: the app from
/// the vault, the tokens from the profile's own slot (#214).
/// `account` is the one the connection began with (see [`saved_profile`]).
fn oauth_app(
    config: &CloudConfig,
    id_key: &str,
    secret_key: &str,
    account: Option<i64>,
) -> Result<OAuthApp, String> {
    let param_region = config
        .connection_params
        .get("region")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if let (Ok(client_id), Ok(client_secret)) =
        (get_param(config, id_key), get_param(config, secret_key))
    {
        return Ok(OAuthApp {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            profile_id: String::new(),
            region: param_region,
            root: None,
            overlay_binding: serde_json::Value::Null,
        });
    }

    let store = credential_store::CredentialStore::from_cache()
        .ok_or_else(|| "Credential vault not open".to_string())?;
    let profile = saved_profile(&store, config, account)?
        .ok_or_else(|| format!("No saved profile named '{}'", config.server_profile))?;
    let cred_key = crate::bridge_commands::oauth_client_cred_key(&config.protocol_type)
        .ok_or_else(|| format!("'{}' has no OAuth app", config.protocol_type))?;
    let (client_id, client_secret) =
        crate::bridge_commands::resolve_oauth_client_config(&store, cred_key);
    if client_id.is_empty() {
        return Err(format!(
            "No OAuth app credentials for '{}' in the vault: connect the profile once from My Servers",
            config.protocol_type
        ));
    }
    let mut options = HashMap::new();
    crate::profile_loader::apply_profile_options(&mut options, &profile);
    Ok(OAuthApp {
        client_id,
        client_secret,
        profile_id: options.remove("profile_id").unwrap_or_default(),
        region: options.remove("region").or(param_region),
        root: Some(profile_root(&profile)?),
        overlay_binding: overlay_binding(Some(&profile)),
    })
}

/// OAuth receipts require a stable authenticated account, not merely a reusable token slot.
fn opened_oauth(provider: Box<dyn StorageProvider>, app: &OAuthApp) -> OpenedCloudProvider {
    let account = provider
        .durable_account_identity()
        .filter(|value| !value.trim().is_empty());
    let endpoint = provider.endpoint_identity();
    let identity = account.map(|account| {
        identity_digest(serde_json::json!({
            "protocol": endpoint.protocol, "host": endpoint.host, "account": account,
            "app": app.client_id, "slot": app.profile_id, "region": app.region,
            "root": app.root, "overlay": overlay_identity(&app.overlay_binding),
        }))
    });
    OpenedCloudProvider {
        provider,
        identity,
        overlay_binding: app.overlay_binding.clone(),
        account: None,
        profile_id: Some(app.profile_id.clone()).filter(|id| !id.trim().is_empty()),
        endpoint: None,
        dav_folder: None,
    }
}

fn warn_google_drive_without_cleanup_identity(provider: &GoogleDriveProvider) {
    if provider.durable_account_identity().is_some() || provider.account_email().is_none() {
        return;
    }
    let message = "AeroCloud: Google Drive returned no usable permissionId; transfers can proceed, but One-way Update cleanup receipts are disabled for this connection. Review remote orphans manually.".to_string();
    tracing::warn!("{message}");
    crate::providers::report_warning(message);
}

async fn create_google_drive(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let app = oauth_app(config, "client_id", "client_secret", account)?;
    let gc = GoogleDriveConfig::new(&app.client_id, &app.client_secret);
    let mut p = GoogleDriveProvider::new(gc)
        .with_profile_id(&app.profile_id)
        .with_credential_user(account);
    p.connect()
        .await
        .map_err(|e| format!("Google Drive: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    warn_google_drive_without_cleanup_identity(&p);
    info!("AeroCloud: connected to Google Drive");
    Ok(opened_oauth(Box::new(p), &app))
}

async fn create_dropbox(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let app = oauth_app(config, "client_id", "client_secret", account)?;
    let dc = DropboxConfig::new(&app.client_id, &app.client_secret);
    let mut p = DropboxProvider::new(dc)
        .with_profile_id(&app.profile_id)
        .with_credential_user(account);
    p.connect().await.map_err(|e| format!("Dropbox: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    info!("AeroCloud: connected to Dropbox");
    Ok(opened_oauth(Box::new(p), &app))
}

async fn create_onedrive(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let app = oauth_app(config, "client_id", "client_secret", account)?;
    let oc = OneDriveConfig::new(&app.client_id, &app.client_secret);
    let mut p = OneDriveProvider::new(oc)
        .with_profile_id(&app.profile_id)
        .with_credential_user(account);
    p.connect().await.map_err(|e| format!("OneDrive: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    info!("AeroCloud: connected to OneDrive");
    Ok(opened_oauth(Box::new(p), &app))
}

async fn create_box(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let app = oauth_app(config, "client_id", "client_secret", account)?;
    let bc = BoxConfig::new(&app.client_id, &app.client_secret);
    let mut p = BoxProvider::new(bc)
        .with_profile_id(&app.profile_id)
        .with_credential_user(account);
    p.connect().await.map_err(|e| format!("Box: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    info!("AeroCloud: connected to Box");
    Ok(opened_oauth(Box::new(p), &app))
}

async fn create_pcloud(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let app = oauth_app(config, "client_id", "client_secret", account)?;
    let region = crate::provider_commands::pcloud_connect_region(
        &app.profile_id,
        account,
        app.region.clone(),
    );
    let pc = PCloudConfig::new(&app.client_id, &app.client_secret, &region);
    let mut p = PCloudProvider::new(pc)
        .with_profile_id(&app.profile_id)
        .with_credential_user(account);
    p.connect().await.map_err(|e| format!("pCloud: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    Ok(opened_pcloud(p, app))
}

/// The region of the receipt is the one that answered, not the one the
/// connection started with: the next open starts from the first, and must find
/// the same receipt.
fn opened_pcloud(p: PCloudProvider, mut app: OAuthApp) -> OpenedCloudProvider {
    app.region = Some(p.region().to_owned());
    info!("AeroCloud: connected to pCloud ({})", p.region());
    opened_oauth(Box::new(p), &app)
}

async fn create_zoho(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let mut app = oauth_app(config, "client_id", "client_secret", account)?;
    // The profile's region, then the one stored at authorization, as the normal
    // connect path resolves it.
    let region = app
        .region
        .clone()
        .or_else(|| {
            credential_store::CredentialStore::from_cache()
                .and_then(|store| store.get("oauth_zohoworkdrive_region").ok())
        })
        .unwrap_or_else(|| "us".to_string());
    app.region = Some(region.clone());
    let zc = ZohoWorkdriveConfig::new(&app.client_id, &app.client_secret, &region);
    let mut p = ZohoWorkdriveProvider::new(zc)
        .with_profile_id(&app.profile_id)
        .with_credential_user(account);
    p.connect()
        .await
        .map_err(|e| format!("Zoho WorkDrive: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    info!("AeroCloud: connected to Zoho WorkDrive ({})", region);
    Ok(opened_oauth(Box::new(p), &app))
}

// ── OAuth1 (4shared) ───────────────────────────────────────────────

async fn create_fourshared(
    config: &CloudConfig,
    account: Option<i64>,
) -> Result<OpenedCloudProvider, String> {
    let app = oauth_app(config, "consumer_key", "consumer_secret", account)?;
    // The tokens live where the 4shared connect path stores them: the
    // profile's slot, or the provider singleton for a legacy config, read
    // for the account the connection began with.
    let (access_token, access_token_secret) =
        crate::provider_commands::load_fourshared_tokens_for(&app.profile_id, account)?;

    let fs_config = FourSharedConfig {
        consumer_key: app.client_id.clone(),
        consumer_secret: SecretString::from(app.client_secret.clone()),
        access_token: SecretString::from(access_token),
        access_token_secret: SecretString::from(access_token_secret),
    };

    let mut p = FourSharedProvider::new(fs_config).with_profile_id(&app.profile_id);
    p.connect().await.map_err(|e| format!("4shared: {}", e))?;
    enter_profile_root(&mut p, app.root.as_deref()).await?;
    info!("AeroCloud: connected to 4shared");
    Ok(opened_oauth(Box::new(p), &app))
}

#[cfg(test)]
mod tests {

    /// Review on #1712 (comment 4900143278), through the real producers: a
    /// saved WebDAV profile `127.0.0.1:1900/dav` with no separate port field
    /// is built by the MCP pool (`create_provider_from_vault`, the host as
    /// written and no port) and by AeroCloud (`direct_provider_config`, the
    /// port split out by `parse_server_field`). For `webdavScheme` unset,
    /// `auto` and `https`, both providers open the same URL, and it is the
    /// endpoint each producer's identity names: the profile's
    /// (`endpoint_of`, the MCP preview identity and the `dav` answer's key)
    /// and the AeroCloud connection config's (`answers_for_config`).
    #[test]
    fn the_mcp_and_aerocloud_producers_open_the_endpoint_their_identity_names() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::the_mcp_and_aerocloud_producers_open_the_endpoint_their_identity_names",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("factory-scheme-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("factory-scheme-test-pass", None)
            .expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let user = partitions::cli_get_active_user(&store)
            .expect("active user")
            .expect("the fixture account")
            .id;
        partitions::store_credential_for_user(&store, user, "server_srv_scheme", "server", "pw")
            .expect("store the password");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let url_of = |mut provider: Box<dyn crate::providers::StorageProvider>| {
            provider
                .as_any_mut()
                .downcast_mut::<crate::providers::webdav::WebDavProvider>()
                .expect("a WebDAV provider")
                .configured_url()
                .to_string()
        };

        for (scheme, url) in [
            (None, "http://127.0.0.1:1900/dav"),
            (Some("auto"), "http://127.0.0.1:1900/dav"),
            (Some("https"), "https://127.0.0.1:1900/dav"),
        ] {
            let mut profile = serde_json::json!({
                "id": "srv_scheme", "name": "Scheme", "protocol": "webdav",
                "host": "127.0.0.1:1900/dav", "username": "u",
            });
            if let Some(scheme) = scheme {
                profile["options"] = serde_json::json!({ "webdavScheme": scheme });
            }
            partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
                .expect("store the profile");

            // The MCP producer.
            let (mcp_provider, _, _, _, mcp_profile, _, _, _) = runtime
                .block_on(crate::mcp::pool::create_provider_from_vault(
                    "srv_scheme",
                    None,
                    None,
                ))
                .expect("the MCP producer builds");
            assert_eq!(url_of(mcp_provider), url, "MCP {scheme:?}");
            assert_eq!(
                crate::jianguoyun_dav_folder::endpoint_of(&mcp_profile)
                    .0
                    .as_deref(),
                Some(url),
                "MCP identity {scheme:?}"
            );

            // The AeroCloud producer.
            let config = CloudConfig {
                protocol_type: "webdav".into(),
                server_profile: "Scheme".into(),
                server_profile_id: Some("srv_scheme".into()),
                ..CloudConfig::default()
            };
            let (cloud_profile, provider_config) =
                direct_provider_config(&store, &config, ProviderType::WebDav, Some(user))
                    .expect("the AeroCloud producer builds");
            let cloud_profile = cloud_profile.expect("the saved profile");
            let cloud_provider = crate::providers::ProviderFactory::create(&provider_config)
                .expect("the AeroCloud provider");
            assert_eq!(url_of(cloud_provider), url, "AeroCloud {scheme:?}");
            assert_eq!(
                crate::jianguoyun_dav_folder::endpoint_of(&cloud_profile)
                    .0
                    .as_deref(),
                Some(url),
                "AeroCloud identity {scheme:?}"
            );
            assert!(
                crate::jianguoyun_dav_folder::answers_for_config(&cloud_profile, &provider_config),
                "AeroCloud config identity {scheme:?}"
            );
        }
        CredentialStore::clear_cache();
    }

    /// Round 12 on #1712 (R12-1): an AeroCloud job's explicit `port` param
    /// is the port it opens, also when the saved WebDAV server field writes a
    /// port in its authority and its collection name ends in `:digits`
    /// (`h.test:80/dav:123`, kept whole by the split so the builder does not
    /// read `/dav:123` as port 123). The job's port replaces the authority's,
    /// the path stays as written, and the stored `dav` answer, which names
    /// the profile's own endpoint, is not used for the job's other one.
    #[test]
    fn an_aerocloud_job_port_replaces_the_port_its_webdav_server_field_writes() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::an_aerocloud_job_port_replaces_the_port_its_webdav_server_field_writes",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("factory-job-port-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("factory-job-port-test-pass", None)
            .expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let user = partitions::cli_get_active_user(&store)
            .expect("active user")
            .expect("the fixture account")
            .id;
        partitions::store_credential_for_user(&store, user, "server_srv_job", "server", "pw")
            .expect("store the password");

        let mut mismatches = Vec::new();
        for (host, option_port, job_port, url, answers) in [
            (
                "h.test:80/dav:123",
                None,
                serde_json::Value::Null,
                "http://h.test/dav:123",
                true,
            ),
            (
                "h.test:80/dav:123",
                None,
                serde_json::json!(443),
                "https://h.test/dav:123",
                false,
            ),
            (
                "h.test:80/dav:123",
                None,
                serde_json::json!(8443),
                "https://h.test:8443/dav:123",
                false,
            ),
            (
                "[::1]:80/dav:123",
                None,
                serde_json::Value::Null,
                "http://[::1]/dav:123",
                true,
            ),
            (
                "[::1]:80/dav:123",
                None,
                serde_json::json!(443),
                "https://[::1]/dav:123",
                false,
            ),
            (
                "[::1]:80/dav:123",
                None,
                serde_json::json!(8443),
                "http://[::1]:8443/dav:123",
                false,
            ),
            // CloudPanel appended the port after a collection ending in :digits.
            (
                "h.test/dav:80:123",
                None,
                serde_json::Value::Null,
                "https://h.test:123/dav:80",
                true,
            ),
            (
                "h.test/dav:80:123",
                None,
                serde_json::json!(443),
                "https://h.test/dav:80",
                false,
            ),
            (
                "h.test/dav:123:80",
                None,
                serde_json::json!(443),
                "https://h.test/dav:123",
                false,
            ),
            // An option in the profile is not an explicit job override.
            (
                "h.test:443/dav:123",
                Some(80),
                serde_json::Value::Null,
                "https://h.test/dav:123",
                true,
            ),
            (
                "h.test:443/dav:123",
                Some(80),
                serde_json::json!("8443"),
                "https://h.test:8443/dav:123",
                false,
            ),
            (
                "h.test:443/dav",
                Some(80),
                serde_json::Value::Null,
                "https://h.test/dav",
                true,
            ),
            // Controls: the CloudPanel form without a job port, and a job
            // port beside a field whose authority names none.
            (
                "h.test/dav:123",
                None,
                serde_json::Value::Null,
                "https://h.test:123/dav",
                true,
            ),
            (
                "h.test/dav",
                None,
                serde_json::json!(8443),
                "https://h.test:8443/dav",
                false,
            ),
            // A full URL keeps its own authority, as before.
            (
                "http://h.test:80/dav:123",
                None,
                serde_json::json!(443),
                "http://h.test:80/dav:123",
                true,
            ),
        ] {
            let mut profile = serde_json::json!({
                "id": "srv_job", "name": "Job", "protocol": "webdav",
                "host": host, "username": "u",
                "options": { "webdavScheme": "auto" },
            });
            profile[crate::jianguoyun_dav_folder::FIELD] = "present".into();
            // Each row supplies a fresh answer, even when reusing the profile id.
            profile[crate::jianguoyun_dav_folder::STATED_FIELD] = true.into();
            if let Some(port) = option_port {
                profile["options"]["port"] = port.into();
            }
            partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
                .expect("store the profile");
            let config = CloudConfig {
                protocol_type: "webdav".into(),
                server_profile: "Job".into(),
                server_profile_id: Some("srv_job".into()),
                connection_params: if job_port.is_null() {
                    serde_json::Value::Null
                } else {
                    serde_json::json!({ "port": job_port })
                },
                ..CloudConfig::default()
            };
            let saved = saved_profile(&store, &config, Some(user)).unwrap().unwrap();
            assert_eq!(saved[crate::jianguoyun_dav_folder::FIELD], "present");
            let (cloud_profile, provider_config) =
                direct_provider_config(&store, &config, ProviderType::WebDav, Some(user))
                    .expect("the AeroCloud producer builds");
            let cloud_profile = cloud_profile.expect("the saved profile");
            let opened = crate::providers::types::WebDavConfig::opened_url(&provider_config)
                .expect("the URL the WebDAV provider opens");
            let matches =
                crate::jianguoyun_dav_folder::answers_for_config(&cloud_profile, &provider_config);
            let kept = cloud_profile
                .get(crate::jianguoyun_dav_folder::FIELD)
                .and_then(|v| v.as_str());
            if opened != url || matches != answers || kept != answers.then_some("present") {
                mismatches.push(format!("{host} job {job_port:?}: got {opened}, matches={matches}, kept={kept:?}, expected {url}, answers={answers}"));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));

        // Direct factory test for top-level profile `port` fallback on scheme URLs:
        // a scheme URL without an authority port takes `profile["port"]`, while an
        // explicit port in the URL authority still wins.
        for (host, profile_port, expected) in [
            ("https://h.test/dav", 8443u16, "https://h.test:8443/dav"),
            (
                "https://h.test:9443/dav",
                8443u16,
                "https://h.test:9443/dav",
            ),
        ] {
            let profile = serde_json::json!({
                "id": "srv_job", "name": "Job", "protocol": "webdav",
                "host": host, "port": profile_port, "username": "u",
                "options": { "webdavScheme": "auto" },
            });
            partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
                .expect("store the profile");
            let config = CloudConfig {
                protocol_type: "webdav".into(),
                server_profile: "Job".into(),
                server_profile_id: Some("srv_job".into()),
                ..CloudConfig::default()
            };
            let (_, provider_config) =
                direct_provider_config(&store, &config, ProviderType::WebDav, Some(user))
                    .expect("direct_provider_config builds");
            let opened = crate::providers::types::WebDavConfig::opened_url(&provider_config)
                .expect("opened_url resolves");
            assert_eq!(opened, expected, "{host} port={profile_port}");
        }
        CredentialStore::clear_cache();
    }

    #[test]
    fn a_gui_binding_follows_the_folder_the_live_connection_opened() {
        let mut profile = serde_json::json!({
            "protocol": "webdav", "providerId": "jianguoyun",
            "host": "https://dav.jianguoyun.com/dav", "initialPath": "/dav/",
        });
        for answer in [None, Some("absent"), Some("present")] {
            if let Some(value) = answer {
                profile[crate::jianguoyun_dav_folder::FIELD] = value.into();
            }
            for (live, expected) in [
                (Some("/"), "/"),
                (None, "/"),
                (Some("/dav/"), "/dav/"),
                (Some("/dav"), "/dav/"),
                (Some("/other/"), "/other/"),
                (Some("/dav "), "/dav "),
            ] {
                assert_eq!(
                    live_dav_folder(&profile, live).as_deref(),
                    Some(expected),
                    "{answer:?} {live:?}"
                );
            }
        }
        profile["initialPath"] = "/dav/projects".into();
        assert_eq!(live_dav_folder(&profile, Some("/dav/projects")), None);
    }

    use super::*;
    use crate::providers::{ProviderError, RemoteEntry};

    /// The identity main computes for an unpadded overlay profile
    /// (`a_padded_overlay_root_gets_its_own_identity_and_no_other_changes`).
    const MAIN_PLAIN_OVERLAY_IDENTITY: &str =
        "b508e9171a954fd9671fc8f22109b84c99ad38842d735dd62e79c27c58e84fd3";

    /// The identity main computes for a WebDAV profile rooted at `/reports`
    /// with the remote folder `/`
    /// (`an_unpadded_webdav_slash_profile_keeps_main_identity`).
    const MAIN_WEBDAV_SLASH_IDENTITY: &str =
        "efe9a1aa8d565ac4bdeafb6efdde59d63fbeeee230e7de4577ae3baf5c0c87f6";

    /// The account captured when a connection began, compared after the
    /// profile and credential reads: another account, or the same one
    /// activated again (A, B, A, a new activation revision), refuses.
    #[test]
    fn a_switch_between_the_reads_refuses_before_connecting() {
        use crate::user_partitions::gui_account_snapshot_for_test as snapshot;
        let captured = snapshot(Some(1), 4);
        assert!(account_still(&captured, |c| Ok(*c == snapshot(Some(1), 4))).is_ok());
        assert!(account_still(&captured, |c| Ok(*c == snapshot(Some(2), 5))).is_err());
        assert!(
            account_still(&captured, |c| Ok(*c == snapshot(Some(1), 6))).is_err(),
            "A, B, A"
        );
        assert!(account_still(&captured, |_| Err("db locked".into())).is_err());
    }

    /// Outside a connection there is nothing captured, and nothing to refuse.
    #[tokio::test]
    async fn the_recheck_needs_a_captured_account() {
        assert!(recheck_connecting_account().await.is_ok());
    }

    /// The recheck sits between the reads and the first byte to a host: after
    /// `direct_provider_config`, which reads the profile and its credentials
    /// for the captured account, and before `ProviderFactory::create`, so no
    /// provider is built, let alone connected, with credentials read across a
    /// switch.
    #[test]
    fn the_recheck_comes_before_the_provider_is_built() {
        let source = include_str!("cloud_provider_factory.rs");
        let body_of = |signature: &str| {
            let body = &source[source.find(signature).unwrap()..];
            &body[..body.find("\n}\n").unwrap()]
        };
        // Both reads are the builder's settings, read for `account`: the
        // saved profile first, then the credentials of that profile.
        let settings = body_of("fn direct_provider_config(");
        let profile_read = settings
            .find("saved_profile(store, config, account)?")
            .unwrap();
        let credential_read = settings
            .find("profile_creds(store, profile, account)?")
            .unwrap();
        assert!(profile_read < credential_read);
        let body = body_of("async fn create_via_factory(");
        let read = body
            .find("direct_provider_config(&store, config, provider_type, account)")
            .unwrap();
        let recheck = body.find("recheck_connecting_account().await").unwrap();
        let create = body
            .find("ProviderFactory::create(&provider_config)")
            .unwrap();
        assert!(read < recheck && recheck < create);
    }

    /// Review on #1712 (round 13): a saved WebDAV profile `host:80/team` with
    /// the separate port 443 opened `https://host:80/team` before a written
    /// port was honored and opens `http://host/team` now. Its target key must
    /// not be the one the old collection's history was saved under; a profile
    /// that opens the same collection in both builds keeps its key.
    #[test]
    fn a_webdav_target_follows_the_endpoint_the_server_field_now_opens() {
        let webdav = |host: &str, port: u16| ProviderConfig {
            name: "saved profile".into(),
            provider_type: ProviderType::WebDav,
            host: host.into(),
            port: Some(port),
            username: Some("alice".into()),
            password: Some("synthetic-password".into()),
            initial_path: None,
            extra: HashMap::new(),
        };
        let none = serde_json::Value::Null;
        let now = |config: &ProviderConfig| {
            gui_target_identity(
                Some(config),
                config.provider_type,
                Some("acct"),
                None,
                &none,
            )
            .unwrap()
        };
        // The key every earlier build gave the same config: host and port as
        // saved, no endpoint.
        let earlier = |config: &ProviderConfig| {
            let (principal, options) = target_selectors(config);
            format!(
                "target-v1:{}",
                identity_digest(serde_json::json!({
                    "surface": "gui-v1", "protocol": config.provider_type.to_string(),
                    "host": config.host,
                    "port": config.port.unwrap_or(config.provider_type.default_port()),
                    "principal": principal, "account": "acct", "root": config.initial_path,
                    "options": options, "overlay": serde_json::Value::Null,
                }))
            )
        };

        // Regression: another collection after the upgrade, so another key.
        let moved = webdav("dav.example.test:80/team", 443);
        assert_eq!(
            crate::providers::types::WebDavConfig::opened_url_before_written_port(&moved).unwrap(),
            "https://dav.example.test:80/team"
        );
        assert_eq!(
            crate::providers::types::WebDavConfig::opened_url(&moved).unwrap(),
            "http://dav.example.test/team"
        );
        assert_ne!(now(&moved), earlier(&moved));
        // The new key is stable, and follows the endpoint, not the display name.
        let mut renamed = moved.clone();
        renamed.name = "renamed".into();
        assert_eq!(now(&renamed), now(&moved));
        assert_ne!(now(&webdav("dav.example.test:8080/team", 443)), now(&moved));

        // #1826 Requested #304: a scheme URL whose port field now moves the
        // port it opens also moves to a fresh target key, and one that still
        // opens the same endpoint (https on 443, http on the form default 443)
        // keeps its history.
        let moved_url = webdav("https://dav.example.test/team", 8443);
        assert_eq!(
            crate::providers::types::WebDavConfig::opened_url_before_written_port(&moved_url)
                .unwrap(),
            "https://dav.example.test/team"
        );
        assert_eq!(
            crate::providers::types::WebDavConfig::opened_url(&moved_url).unwrap(),
            "https://dav.example.test:8443/team"
        );
        assert_ne!(now(&moved_url), earlier(&moved_url));

        // Control: the same collection in both builds keeps the earlier key,
        // and so keeps its history. No written port; a written port equal to
        // the separate one (`https://h:443/team` is `https://h/team`).
        for same in [
            webdav("dav.example.test/team", 443),
            webdav("dav.example.test:443/team", 443),
            webdav("dav.example.test", 443),
            webdav("https://dav.example.test/team", 443),
            webdav("http://dav.example.test/team", 443),
            webdav("http://dav.example.test/team", 80),
        ] {
            assert_eq!(now(&same), earlier(&same), "{}", same.host);
        }
        // Control: another provider is untouched.
        let mut other = webdav("dav.example.test:80/team", 443);
        other.provider_type = ProviderType::Ftp;
        assert_eq!(now(&other), earlier(&other));
    }

    /// AeroCloud's `resolved_target_identity` carries the same endpoint
    /// binding as `gui_target_identity`: a scheme URL whose port field now
    /// moves the endpoint to 8443 gets a fresh identity, while one that still
    /// opens the same collection keeps the digest earlier builds computed.
    #[test]
    fn an_aerocloud_webdav_target_follows_a_scheme_url_endpoint_that_moves() {
        let webdav = |host: &str, port: u16| ProviderConfig {
            name: "saved profile".into(),
            provider_type: ProviderType::WebDav,
            host: host.into(),
            port: Some(port),
            username: Some("alice".into()),
            password: Some("synthetic-password".into()),
            initial_path: None,
            extra: HashMap::new(),
        };
        let binding = serde_json::Value::Null;
        let earlier = |config: &ProviderConfig| {
            let (principal, options) = target_selectors(config);
            identity_digest(serde_json::json!({
                "protocol": config.provider_type.to_string(), "host": config.host, "port": config.port.unwrap_or(config.provider_type.default_port()),
                "principal": principal, "account": Some("acct"), "root": config.initial_path,
                "options": options, "overlay": overlay_identity(&binding),
            }))
        };
        let id = |config: &ProviderConfig| {
            resolved_target_identity(config, &binding, Some("acct")).unwrap()
        };

        for moved in [
            webdav("https://dav.example.test/team", 8443),
            webdav("dav.example.test:80/team", 443),
        ] {
            assert_ne!(id(&moved), earlier(&moved), "{}", moved.host);
        }
        assert_ne!(
            id(&webdav("https://dav.example.test/team", 8443)),
            id(&webdav("https://dav.example.test/team", 443))
        );
        for same in [
            webdav("https://dav.example.test/team", 443),
            webdav("http://dav.example.test/team", 443),
            webdav("http://dav.example.test/team", 80),
            webdav("https://dav.example.test:8443/team", 443),
            webdav("dav.example.test/team", 8443),
        ] {
            assert_eq!(id(&same), earlier(&same), "{}", same.host);
        }
    }

    /// Through `direct_provider_config`: a scheme-URL WebDAV profile keeps
    /// the pre-PR `config.port` (`None`) whenever the port field does not
    /// move the URL `opened_url` builds, so `resolved_target_identity` (which
    /// hashes `config.port`) keeps its pre-PR digest and cleanup receipts.
    /// Only when the port field changes the opened URL is it passed on.
    #[test]
    fn an_aerocloud_scheme_url_keeps_its_port_config_unless_the_opened_url_moves() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::an_aerocloud_scheme_url_keeps_its_port_config_unless_the_opened_url_moves",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("factory-scheme-port-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("factory-scheme-port-test-pass", None)
            .expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let user = partitions::cli_get_active_user(&store)
            .expect("active user")
            .expect("the fixture account")
            .id;
        partitions::store_credential_for_user(&store, user, "server_srv_port", "server", "pw")
            .expect("store the password");

        let binding = serde_json::Value::Null;
        let build = |host: &str, field_port: u16| {
            let profile = serde_json::json!({
                "id": "srv_port", "name": "Port", "protocol": "webdav",
                "host": host, "port": field_port, "username": "u",
                "options": { "webdavScheme": "auto" },
            });
            partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
                .expect("store the profile");
            let config = CloudConfig {
                protocol_type: "webdav".into(),
                server_profile: "Port".into(),
                server_profile_id: Some("srv_port".into()),
                ..CloudConfig::default()
            };
            let (_, provider_config) =
                direct_provider_config(&store, &config, ProviderType::WebDav, Some(user))
                    .expect("direct_provider_config builds");
            provider_config
        };
        let identity = |provider_config: &ProviderConfig| {
            resolved_target_identity(provider_config, &binding, Some("acct"))
                .expect("an account is named")
        };

        for (host, field_port, opened_url) in [
            ("https://h:8443/dav", 8443u16, "https://h:8443/dav"),
            ("https://h:9443/dav", 8443, "https://h:9443/dav"),
            ("https://h/dav", 80, "https://h/dav"),
            ("https://h/dav", 443, "https://h/dav"),
        ] {
            let provider_config = build(host, field_port);
            let mut pre_pr = provider_config.clone();
            pre_pr.port = None;
            assert_eq!(provider_config.port, None, "{host} on {field_port}");
            assert_eq!(
                crate::providers::types::WebDavConfig::opened_url(&provider_config).unwrap(),
                opened_url,
                "opened URL {host} on {field_port}"
            );
            assert_eq!(
                identity(&provider_config),
                identity(&pre_pr),
                "pre-PR digest must be unchanged for {host} on {field_port}"
            );
        }

        let moved = build("https://h/dav", 8443);
        let mut pre_pr_moved = moved.clone();
        pre_pr_moved.port = None;
        assert_eq!(moved.port, Some(8443));
        assert_eq!(
            crate::providers::types::WebDavConfig::opened_url(&moved).unwrap(),
            "https://h:8443/dav"
        );
        assert_ne!(identity(&moved), identity(&pre_pr_moved));
        CredentialStore::clear_cache();
    }

    /// A history recorded by 4.3.1 from a profile opened in its start folder is
    /// the one of its tab reopened elsewhere, the `{username}` filled as the
    /// connect fills it; no other login's.
    #[test]
    fn a_tab_reopened_elsewhere_knows_the_start_folder_of_its_profile() {
        let target = |folder: &str, username: &str| {
            let config = ProviderConfig {
                name: "server".into(),
                provider_type: ProviderType::Sftp,
                host: "files.example".into(),
                port: None,
                username: Some(username.into()),
                password: None,
                initial_path: Some(folder.into()),
                extra: HashMap::from([("profile_start".into(), "/home/{username}".into())]),
            };
            let none = serde_json::Value::Null;
            gui_sync_target(Some(&config), config.provider_type, None, None, &none).unwrap()
        };
        let reopened = target("/tab", "alice");
        assert!(reopened.owns(target("/home/alice", "alice").connection(), "/data"));
        assert!(!reopened.owns(target("/home/bob", "alice").connection(), "/data"));
        assert!(!reopened.owns(target("/home/bob", "bob").connection(), "/data"));
    }

    /// The folder opened can leave the identity of a history only where
    /// something else says whose files they are: otherwise two accounts used in
    /// one profile share a history, and a compare plans deletions from it.
    #[test]
    fn a_type_read_from_any_folder_names_its_account() {
        // Every type, from the message of a name that is none of them.
        let all = serde_json::from_str::<ProviderType>("\"none\"")
            .unwrap_err()
            .to_string();
        let all: Vec<ProviderType> = all
            .split('`')
            .skip(3)
            .step_by(2)
            .map(|name| serde_json::from_value(name.into()).unwrap())
            .collect();
        assert!(all.contains(&ProviderType::Ftp) && all.contains(&ProviderType::Local));
        // The types whose connection reports the account; the others name it in
        // the settings the identity reads.
        let reporting = [
            (ProviderType::Proton, include_str!("providers/proton.rs")),
            (
                ProviderType::Proton,
                include_str!("providers/proton_native/provider.rs"),
            ),
            (
                ProviderType::Internxt,
                include_str!("providers/internxt.rs"),
            ),
            (
                ProviderType::Jottacloud,
                include_str!("providers/jottacloud.rs"),
            ),
            (ProviderType::FileLu, include_str!("providers/filelu.rs")),
            (ProviderType::Koofr, include_str!("providers/koofr.rs")),
            (
                ProviderType::OpenDrive,
                include_str!("providers/opendrive.rs"),
            ),
            (
                ProviderType::YandexDisk,
                include_str!("providers/yandex_disk.rs"),
            ),
            (
                ProviderType::GitHub,
                include_str!("providers/github/mod.rs"),
            ),
            (
                ProviderType::GitLab,
                include_str!("providers/gitlab/mod.rs"),
            ),
            (ProviderType::Swift, include_str!("providers/swift.rs")),
            (ProviderType::Immich, include_str!("providers/immich.rs")),
            (ProviderType::Twake, include_str!("providers/twake.rs")),
            (
                ProviderType::ImageKit,
                include_str!("providers/imagekit.rs"),
            ),
            (
                ProviderType::Cloudinary,
                include_str!("providers/cloudinary.rs"),
            ),
            (ProviderType::Dosya, include_str!("providers/dosya.rs")),
            (
                ProviderType::DrimeCloud,
                include_str!("providers/drime_cloud.rs"),
            ),
        ];
        let one_history = |provider_type, named: bool, account: Option<&str>| {
            let target = |folder: &str| {
                let mut extra = HashMap::new();
                if named {
                    extra.insert("public_key".to_string(), "key".to_string());
                    extra.insert("drive_id".to_string(), "7".to_string());
                }
                if named && provider_type == ProviderType::Peer {
                    extra.insert("peer_namespace".to_string(), "drive".to_string());
                }
                let config = ProviderConfig {
                    name: "server".into(),
                    provider_type,
                    host: "files.example".into(),
                    port: None,
                    username: named.then(|| "alice".into()),
                    password: None,
                    initial_path: Some(folder.into()),
                    extra,
                };
                let none = serde_json::Value::Null;
                gui_sync_target(Some(&config), provider_type, account, None, &none).unwrap()
            };
            target("/one").identity_for("/docs") == target("/two").identity_for("/docs")
        };
        for provider in all {
            assert!(!one_history(provider, false, None), "{provider}");
            if crate::sync::opened_folder(provider) == crate::sync::OpenedFolder::Root {
                assert!(!one_history(provider, true, Some("acct")), "{provider}");
                continue;
            }
            assert!(one_history(provider, true, Some("acct")), "{provider}");
            let sources: Vec<&str> = reporting
                .iter()
                .filter(|(kind, _)| *kind == provider)
                .map(|(_, source)| *source)
                .collect();
            let reports = !sources.is_empty()
                && sources.iter().all(|source| {
                    source.contains("fn sync_namespace_identity(&self)")
                        || source.contains("fn account_email(&self)")
                });
            assert!(
                one_history(provider, true, None) || reports,
                "{provider}: nothing names its account, so its `OpenedFolder` is `Root`"
            );
        }
    }

    /// Another bucket, endpoint or region is never the same target, whatever
    /// folder either connection opened.
    #[test]
    fn an_s3_history_never_serves_another_bucket_endpoint_or_region() {
        let target = |folder: Option<&str>, changed: Option<&str>| {
            let mut extra = HashMap::from([
                ("bucket".to_string(), "b".to_string()),
                ("endpoint".to_string(), "https://s3.example".to_string()),
                ("region".to_string(), "r1".to_string()),
            ]);
            if let Some(option) = changed {
                extra.insert(option.to_string(), "other".to_string());
            }
            let config = ProviderConfig {
                name: "s3".into(),
                provider_type: ProviderType::S3,
                host: "s3.example".into(),
                port: None,
                username: Some("key".into()),
                password: None,
                initial_path: folder.map(str::to_string),
                extra,
            };
            let none = serde_json::Value::Null;
            gui_sync_target(Some(&config), ProviderType::S3, None, None, &none).unwrap()
        };
        let here = target(None, None);
        assert!(here.owns(target(Some("/docs"), None).connection(), "/docs"));
        for option in ["bucket", "endpoint", "region"] {
            for folder in [None, Some("/"), Some("/docs")] {
                let other = target(folder, Some(option));
                assert_ne!(other.identity_for("/docs"), here.identity_for("/docs"));
                assert!(
                    !here.owns(&other.identity_for("/docs"), "/docs"),
                    "{option}"
                );
                assert!(!here.owns(other.connection(), "/docs"), "{option}");
            }
        }
    }

    /// The target a GUI sync index records changes with every selector of the
    /// addressed namespace, the account and the overlay, and with nothing
    /// else: a renamed profile or a rotated password is the same target.
    #[test]
    fn the_gui_target_identity_follows_the_addressed_target_only() {
        let original = ProviderConfig {
            name: "saved profile".into(),
            provider_type: ProviderType::S3,
            host: "first.example".into(),
            port: Some(443),
            username: Some("access-id".into()),
            password: Some("secret-one".into()),
            initial_path: Some("/root".into()),
            extra: HashMap::from([
                ("bucket".into(), "first-bucket".into()),
                ("region".into(), "first-region".into()),
            ]),
        };
        let id = |config: &ProviderConfig, account: Option<&str>, overlay: bool| {
            let overlay = if overlay {
                serde_json::json!({"kind": "rclone-crypt", "offSuffix": ".bin"})
            } else {
                serde_json::Value::Null
            };
            gui_target_identity(Some(config), config.provider_type, account, None, &overlay)
                .unwrap()
        };
        let expected = id(&original, Some("acct"), false);
        assert!(expected.starts_with("target-v1:"));
        assert!(!expected.contains("secret-one") && !expected.contains("access-id"));
        let mut same = original.clone();
        same.name = "renamed".into();
        same.password = Some("secret-two".into());
        assert_eq!(id(&same, Some("acct"), false), expected);
        for change in [
            "host",
            "port",
            "username",
            "root",
            "bucket",
            "region",
            "branch",
            "imagekit_id",
            "peer_namespace",
            "peer_local_folder",
            "client_id",
            "app_key",
        ] {
            let mut changed = original.clone();
            match change {
                "host" => changed.host = "second.example".into(),
                "port" => changed.port = Some(9443),
                "username" => changed.username = Some("other-id".into()),
                "root" => changed.initial_path = Some("/other".into()),
                option => {
                    changed
                        .extra
                        .insert(option.into(), format!("other-{option}"));
                }
            }
            assert_ne!(id(&changed, Some("acct"), false), expected, "{change}");
        }
        assert_ne!(id(&original, Some("other-acct"), false), expected);
        assert_ne!(id(&original, Some("acct"), true), expected);
        // A Dosya workspace is one target under any of its option names, for
        // the GUI and for AeroCloud; another workspace, or none, is another.
        let dosya = |options: &[(&str, &str)]| {
            let config = ProviderConfig {
                provider_type: ProviderType::Dosya,
                extra: options
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                ..original.clone()
            };
            let cloud = resolved_target_identity(&config, &serde_json::Value::Null, Some("acct"));
            (id(&config, Some("acct"), false), cloud)
        };
        let team = dosya(&[("workspace_id", "ws_team")]);
        assert_eq!(dosya(&[("workspace", " ws_team ")]), team);
        assert_eq!(dosya(&[("bucket", "ws_team")]), team);
        // The order the provider reads them in decides.
        assert_eq!(
            dosya(&[("workspace_id", "ws_team"), ("bucket", "ws_old")]),
            team
        );
        for other in [dosya(&[("bucket", "ws_other")]), dosya(&[])] {
            assert_ne!(other.0, team.0);
            assert_ne!(other.1, team.1);
        }
        // A provider installed without a config: its type and account; with
        // no account (a 4shared sign-in without an email) no reusable one.
        let none = serde_json::Value::Null;
        let oauth = |account| {
            gui_target_identity(None, ProviderType::GoogleDrive, account, Some("app"), &none)
        };
        assert_eq!(oauth(Some("a@x")), oauth(Some("a@x")));
        assert_ne!(oauth(Some("a@x")), oauth(Some("b@x")));
        assert!(oauth(None).is_none());
        assert!(
            gui_target_identity(None, ProviderType::FourShared, Some(" "), None, &none).is_none()
        );
        // The OAuth app is part of the target (an "app folder" app sees
        // another root of the same account); a blank id is no id.
        let app =
            |client| gui_target_identity(None, ProviderType::Dropbox, Some("a@x"), client, &none);
        assert_ne!(app(Some("app-one")), app(Some("app-two")));
        assert_ne!(app(Some("app-one")), app(None));
        assert_eq!(app(Some(" ")), app(None));
        // Two overlays that name the same files differently are two targets.
        let suffixed = |suffix: &str| {
            let overlay = serde_json::json!({"kind": "rclone-crypt", "offSuffix": suffix});
            gui_target_identity(
                Some(&original),
                original.provider_type,
                Some("acct"),
                None,
                &overlay,
            )
        };
        assert_ne!(suffixed(".bin"), suffixed(".enc"));
        // The legacy FTP session: server and login.
        let legacy = legacy_ftp_target_identity("ftp.example:21", "alice");
        assert_eq!(
            legacy,
            legacy_ftp_target_identity(" FTP.example:21 ", "alice")
        );
        assert_ne!(
            legacy,
            legacy_ftp_target_identity("ftp.example:2121", "alice")
        );
        assert_ne!(legacy, legacy_ftp_target_identity("ftp.example:21", "bob"));
    }

    #[test]
    fn a_pcloud_receipt_names_the_region_that_answered() {
        let identity = |started: Option<&str>, answered: &str, account: u64| {
            let app = OAuthApp {
                overlay_binding: serde_json::Value::Null,
                client_id: "app".into(),
                client_secret: "secret".into(),
                profile_id: "profile".into(),
                region: started.map(str::to_owned),
                root: Some("/root".into()),
            };
            opened_pcloud(
                PCloudProvider::connected_as_for_test(answered, account),
                app,
            )
            .identity
            .expect("an authenticated account has a receipt")
        };
        let known = identity(Some("us"), "us", 7);
        assert_eq!(identity(Some("eu"), "us", 7), known);
        assert_eq!(identity(None, "us", 7), known);
        assert_ne!(identity(Some("us"), "eu", 7), known);
        assert_ne!(identity(Some("us"), "us", 8), known);
    }

    #[test]
    fn receipt_identity_follows_resolved_target_even_when_profile_labels_do_not_change() {
        let original = ProviderConfig {
            name: "same saved profile".into(),
            provider_type: ProviderType::S3,
            host: "first.example".into(),
            port: Some(443),
            username: Some("access-id".into()),
            password: Some("not fingerprinted".into()),
            initial_path: Some("/root".into()),
            extra: HashMap::from([
                ("bucket".into(), "first-bucket".into()),
                ("region".into(), "first-region".into()),
            ]),
        };
        let binding = serde_json::json!({"enabled":true,"remoteScope":"/crypt","id":"key-one"});
        let expected = resolved_target_identity(&original, &binding, Some("account-one")).unwrap();
        for change in [
            "host", "port", "username", "root", "bucket", "region", "endpoint",
        ] {
            let mut changed = original.clone();
            match change {
                "host" => changed.host = "second.example".into(),
                "port" => changed.port = Some(9443),
                "username" => changed.username = Some("other-access-id".into()),
                "root" => changed.initial_path = Some("/other".into()),
                option => {
                    changed.extra.insert(option.into(), "different".into());
                }
            }
            assert_ne!(
                resolved_target_identity(&changed, &binding, Some("account-one")).unwrap(),
                expected,
                "{change}"
            );
        }
        assert_ne!(
            resolved_target_identity(&original, &binding, Some("account-two")).unwrap(),
            expected
        );
        assert_ne!(
            resolved_target_identity(
                &original,
                &serde_json::json!({"enabled":true,"remoteScope":"/other"}),
                Some("account-one")
            )
            .unwrap(),
            expected
        );
        let mut rotated_secret = original.clone();
        rotated_secret.password = Some("new password".into());
        rotated_secret
            .extra
            .insert("key_passphrase".into(), "secret".into());
        assert_eq!(
            resolved_target_identity(&rotated_secret, &binding, Some("account-one")).unwrap(),
            expected
        );
        let mut unknown = original.clone();
        unknown.username = None;
        assert!(resolved_target_identity(&unknown, &binding, None).is_none());
        assert!(
            resolved_target_identity(&unknown, &binding, Some("known actual account")).is_some()
        );
        let mut bridge = original.clone();
        bridge.provider_type = ProviderType::Proton;
        bridge.username = Some("placeholder login".into());
        assert!(resolved_target_identity(&bridge, &binding, None).is_none());
        assert!(resolved_target_identity(&bridge, &binding, Some("actual account")).is_some());
        for (kind, selector) in [
            (ProviderType::Uploadcare, "public_key"),
            (ProviderType::KDrive, "drive_id"),
        ] {
            let mut namespace = unknown.clone();
            namespace.provider_type = kind;
            namespace
                .extra
                .insert(selector.into(), "first-namespace".into());
            let first = resolved_target_identity(&namespace, &binding, None).unwrap();
            namespace
                .extra
                .insert(selector.into(), "other-namespace".into());
            assert_ne!(
                resolved_target_identity(&namespace, &binding, None).unwrap(),
                first
            );
        }
        let mut display_only = original;
        display_only.provider_type = ProviderType::ImageKit;
        display_only
            .extra
            .insert("imagekit_id".into(), "display-url-only".into());
        assert!(resolved_target_identity(&display_only, &binding, None).is_none());
    }

    #[test]
    fn behavior_and_one_time_auth_inputs_do_not_change_namespace_identity() {
        let mut config = ProviderConfig {
            name: "label".into(),
            provider_type: ProviderType::S3,
            host: "server".into(),
            port: None,
            username: Some("account".into()),
            password: Some("secret".into()),
            initial_path: Some("/root".into()),
            extra: HashMap::from([("bucket".into(), "data".into())]),
        };
        let binding = serde_json::json!({"enabled":true,"remoteScope":"/crypt"});
        let before = resolved_target_identity(&config, &binding, None).unwrap();
        for key in [
            "save_session",
            "logout_on_disconnect",
            "two_factor_code",
            "totp_secret",
            "timeout",
            "verify_cert",
            "retry_count",
            "storage_class",
        ] {
            config.extra.insert(key.into(), "changed".into());
        }
        config.port = Some(ProviderType::S3.default_port());
        config.name = "new label".into();
        let explicit = serde_json::json!({"enabled":true,"kind":"aerocrypt","remoteScope":"/crypt","filenameEncryption":"standard","directoryNameEncryption":true,"withHeader":false,"useDefaultSalt":false,"lastOpened":"volatile"});
        assert_eq!(
            resolved_target_identity(&config, &explicit, None).unwrap(),
            before
        );
        config.extra.insert("bucket".into(), "other".into());
        assert_ne!(
            resolved_target_identity(&config, &explicit, None).unwrap(),
            before
        );
    }

    /// Two accounts hold a Yandex profile under one id. The connection captures
    /// its account, then the other account is activated before the token is
    /// read: the token is still the capturing account's (an unbound read would
    /// answer with the other one's), and the connection is refused, also after
    /// switching back.
    /// H3: in an isolated child (its own data root, vault and partition
    /// database), so it runs with the suite and never reaches a real one.
    #[test]
    fn yandex_token_and_connection_stay_with_the_account_that_began_connecting() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::yandex_token_and_connection_stay_with_the_account_that_began_connecting",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        use crate::providers::oauth2::StoredTokens;
        use crate::user_partitions as partitions;

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("factory-owner-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("factory-owner-test-pass", None).expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account");

        let tokens = |access: &str| StoredTokens {
            access_token: access.into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        };
        // Each account signs the shared profile id in while it is active.
        let login = OAuth2Manager::new();
        login
            .store_tokens(
                OAuthProvider::YandexDisk,
                "shared-profile",
                &tokens("first-account-token"),
            )
            .expect("first account login");
        partitions::set_active_user(&conn, second.id).expect("activate second");
        login
            .store_tokens(
                OAuthProvider::YandexDisk,
                "shared-profile",
                &tokens("second-account-token"),
            )
            .expect("second account login");
        partitions::set_active_user(&conn, first.id).expect("reactivate first");

        // What `create_cloud_connection` captures before its first read.
        let account = partitions::gui_account_snapshot().expect("capture account");
        assert_eq!(account.user, Some(first.id));
        assert!(account_unchanged(&account).is_ok());
        assert_eq!(
            yandex_oauth_access_token(account.user, "shared-profile").as_deref(),
            Some("first-account-token")
        );

        // The switch lands after the capture and before the token read.
        partitions::set_active_user(&conn, second.id).expect("switch to second");
        assert_eq!(
            OAuth2Manager::new()
                .load_tokens(OAuthProvider::YandexDisk, "shared-profile")
                .expect("an unbound read answers for the active account")
                .access_token,
            "second-account-token"
        );
        assert_eq!(
            yandex_oauth_access_token(account.user, "shared-profile").as_deref(),
            Some("first-account-token")
        );
        assert!(account_unchanged(&account).is_err());
        // Back on the first account, the capture is still a stale one.
        partitions::set_active_user(&conn, first.id).expect("switch back");
        assert!(account_unchanged(&account).is_err());
        assert!(yandex_oauth_access_token(account.user, "").is_none());

        CredentialStore::clear_cache();
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(value) => std::env::set_var("AEROFTP_USER_PASSPHRASE", value),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    /// U9: the overlay stack reads the profile and its overlay secrets of the
    /// account the connection began with. Two accounts hold a profile under
    /// one id; only the second binds an overlay (and holds its password).
    /// Captured under the first, then switched to the second before the
    /// stack is composed: the session is not wrapped in the second account's
    /// overlay, and the inner remote sees no write (no marker restored with
    /// the other account's config). The legacy-only capture reads the legacy
    /// owner's partition list the same way, not the shared vault's blob, which
    /// the partitions keep equal to the active account's list.
    #[test]
    fn the_overlay_stack_reads_the_captured_accounts_profile_across_a_switch() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::the_overlay_stack_reads_the_captured_accounts_profile_across_a_switch",
        ) {
            return;
        }

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("overlay-owner-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("overlay-owner-test-pass", None).expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account");
        let plain = serde_json::json!({
            "id": "shared-profile", "name": "Shared", "protocol": "ftp",
            "server": "127.0.0.1", "port": 21, "username": "u",
        });
        let mut bound = plain.clone();
        bound["aeroCryptOverlay"] =
            serde_json::json!({"enabled": true, "kind": "rclone-crypt", "remoteScope": "/Vault"});
        partitions::replace_server_profiles_for(&mut conn, &root_key, first.id, &[plain])
            .expect("the first account's plain profile");
        partitions::replace_server_profiles_for(&mut conn, &root_key, second.id, &[bound])
            .expect("the second account's bound profile");
        partitions::store_credential_for_user(
            &store,
            second.id,
            "aerocrypt_overlay_pw_shared-profile",
            "overlay",
            "second-overlay-password",
        )
        .expect("the second account's overlay password");

        // V1: the shared vault's blob as the partitions keep it, equal to the
        // active account's list (`mirror_active_profiles_to_legacy_blob`):
        // after the switch below that is the second account's crypt-bound
        // profile, with an overlay password in the shared vault. The legacy
        // owner is the first account, whose own list is the plain profile.
        assert_eq!(
            partitions::nonprofile_secret_owner_unpersisted(&conn).expect("legacy owner"),
            Some(first.id)
        );
        store
            .store(
                "config_server_profiles",
                &serde_json::json!([{
                    "id": "shared-profile", "name": "Shared", "protocol": "ftp",
                    "server": "127.0.0.1", "port": 21, "username": "u",
                    "aeroCryptOverlay": {"enabled": true, "kind": "rclone-crypt", "remoteScope": "/Vault"},
                }])
                .to_string(),
            )
            .expect("the active account's mirror");
        store
            .store(
                "aerocrypt_overlay_pw_shared-profile",
                "legacy-overlay-password",
            )
            .expect("an overlay password in the shared vault");
        let account = partitions::gui_account_snapshot().expect("capture account");
        assert_eq!(account.user, Some(first.id));
        partitions::set_active_user(&conn, second.id).expect("switch before the stack");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let compose = |reads: i64| {
            let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut inner = crate::providers::probe_fake::ProbeFake::new();
            inner.shared_writes = Some(writes.clone());
            let mut stack = runtime.block_on(
                crate::crypt_overlay_provider::build_aerocloud_overlay_stack(
                    Box::new(inner),
                    Some("shared-profile"),
                    "Shared",
                    &store,
                    reads,
                ),
            );
            let wrapped = stack.as_mut().ok().map(|stack| {
                stack
                    .as_any_mut()
                    .is::<crate::crypt_overlay_provider::CryptOverlayProvider>()
            });
            let written = writes.lock().unwrap().clone();
            (stack.as_ref().err().cloned(), wrapped, written)
        };
        // The first account's plain profile: not wrapped, nothing written.
        let (error, wrapped, written) = compose(first.id);
        assert_eq!(error, None, "the captured account's plain profile composes");
        assert_eq!(wrapped, Some(false), "not the other account's overlay");
        assert!(written.is_empty(), "{written:?}");
        // V1: the legacy-only capture reads the legacy owner's own list, the
        // first account's plain profile, with the second account active: it
        // does not follow the blob, the active account's mirror, into the
        // second account's overlay.
        let (error, wrapped, written) = compose(partitions::LEGACY_ONLY_ACCOUNT);
        assert_eq!(error, None, "the legacy owner's plain profile composes");
        assert_eq!(
            wrapped,
            Some(false),
            "the legacy owner's own list, not the active account's mirror"
        );
        assert!(written.is_empty(), "{written:?}");
        // Control: the second account's own capture takes its overlay.
        let (error, wrapped, _) = compose(second.id);
        assert_eq!(error, None, "the second account's profile composes");
        assert_eq!(wrapped, Some(true), "the binding is the second's");
        // V1: overlay metadata written through the legacy capture's scope
        // lands in the legacy vault, never in a partition.
        let scope =
            crate::profile_auth::AuthScope::for_captured(&store, partitions::LEGACY_ONLY_ACCOUNT);
        // The reserved id is retained for the resolvers that understand it;
        // the partition writers filter it back to the vault path.
        assert_eq!(scope.user_id, Some(partitions::LEGACY_ONLY_ACCOUNT));
        crate::crypt_overlay_provider::persist_public_overlay_config_for_unlock(
            Some(&scope),
            "shared-profile",
            "{\"v\":1}",
            "c2FsdA==",
        )
        .expect("the legacy scope persists its metadata");
        assert_eq!(
            store
                .get("aerocrypt_overlay_config_shared-profile")
                .ok()
                .as_deref(),
            Some("{\"v\":1}")
        );
        for user in [first.id, second.id] {
            assert!(
                partitions::get_user_credential_for(
                    &conn,
                    &root_key,
                    user,
                    "aerocrypt_overlay_config_shared-profile"
                )
                .expect("partition read")
                .is_none(),
                "no partition receives the legacy metadata"
            );
        }
    }

    /// V1, the positive half: a legacy-only capture of the legacy owner's
    /// crypt-bound profile wraps, with another account active, and takes the
    /// secret the legacy owner keeps. For a profile only the owner holds that
    /// is the vault copy the migration left; for a profile another account
    /// holds too it is the owner's own row, never the vault copy that the
    /// other account's later save wrote over it.
    #[test]
    fn a_legacy_only_overlay_wraps_with_the_legacy_owners_own_secret() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::a_legacy_only_overlay_wraps_with_the_legacy_owners_own_secret",
        ) {
            return;
        }

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("overlay-legacy-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("overlay-legacy-test-pass", None)
            .expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account");
        assert_eq!(
            partitions::nonprofile_secret_owner_unpersisted(&conn).expect("legacy owner"),
            Some(first.id)
        );
        let bound = |id: &str| {
            serde_json::json!({
                "id": id, "name": id, "protocol": "ftp",
                "server": "127.0.0.1", "port": 21, "username": "u",
                "aeroCryptOverlay": {"enabled": true, "kind": "rclone-crypt", "remoteScope": "/Vault"},
            })
        };
        partitions::replace_server_profiles_for(
            &mut conn,
            &root_key,
            first.id,
            &[bound("migrated-profile"), bound("shared-profile")],
        )
        .expect("the legacy owner's bound profiles");
        partitions::replace_server_profiles_for(
            &mut conn,
            &root_key,
            second.id,
            &[bound("shared-profile")],
        )
        .expect("the second account's copy of one of them");
        // As the migration left it: the vault copy, and no row.
        store
            .store(
                "aerocrypt_overlay_pw_migrated-profile",
                "migrated-owner-password",
            )
            .expect("the migrated overlay password");
        // The owner's save, then the second account's save of the same key:
        // each writes the vault and its own row.
        let shared = "aerocrypt_overlay_pw_shared-profile";
        partitions::store_credential_dual_as(&store, Some(first.id), shared, "owner-password")
            .expect("the owner's save");
        partitions::store_credential_dual_as(&store, Some(second.id), shared, "second-password")
            .expect("the second account's save");
        assert_eq!(
            store.get(shared).ok().as_deref(),
            Some("second-password"),
            "the vault holds the last save"
        );
        partitions::set_active_user(&conn, second.id).expect("switch before the stack");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (id, expected) in [
            ("migrated-profile", "migrated-owner-password"),
            ("shared-profile", "owner-password"),
        ] {
            crate::crypt_overlay_provider::overlay_test_seams::take_password();
            let mut stack = runtime.block_on(
                crate::crypt_overlay_provider::build_aerocloud_overlay_stack(
                    Box::new(crate::providers::probe_fake::ProbeFake::new()),
                    Some(id),
                    id,
                    &store,
                    partitions::LEGACY_ONLY_ACCOUNT,
                ),
            );
            let error = stack.as_ref().err().cloned();
            let wrapped = stack.as_mut().ok().map(|stack| {
                stack
                    .as_any_mut()
                    .is::<crate::crypt_overlay_provider::CryptOverlayProvider>()
            });
            assert_eq!(
                error, None,
                "{id}: the legacy owner's bound profile composes"
            );
            assert_eq!(wrapped, Some(true), "{id}: its own overlay");
            assert_eq!(
                crate::crypt_overlay_provider::overlay_test_seams::take_password(),
                Some(Some(expected.to_string())),
                "{id}: the legacy owner's own secret"
            );
        }
    }

    /// A connection that began with no account reads its secrets as the
    /// legacy owner's: the owner's own row where it holds one, even when
    /// another account saved the same key after it and so wrote the vault;
    /// the vault only where no other account holds the key; and a refreshed
    /// token it writes lands in the owner's row, which its readers prefer.
    #[test]
    fn a_legacy_only_read_takes_the_legacy_owners_own_secret() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::a_legacy_only_read_takes_the_legacy_owners_own_secret",
        ) {
            return;
        }

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("legacy-read-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("legacy-read-test-pass", None).expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account");
        assert_eq!(
            partitions::nonprofile_secret_owner_unpersisted(&conn).expect("legacy owner"),
            Some(first.id)
        );
        let shared = "server_shared-profile";
        partitions::store_credential_dual_as(&store, Some(first.id), shared, "owner-password")
            .expect("the owner's save");
        partitions::store_credential_dual_as(&store, Some(second.id), shared, "second-password")
            .expect("the second account's save");
        let second_only = "server_second-profile";
        partitions::store_credential_dual_as(&store, Some(second.id), second_only, "second-only")
            .expect("a key only the second account saved");
        assert_eq!(store.get(shared).ok().as_deref(), Some("second-password"));
        assert_eq!(store.get(second_only).ok().as_deref(), Some("second-only"));
        let migrated = "server_migrated-profile";
        store
            .store(migrated, "migrated-owner-password")
            .expect("a vault copy no account has a row of");
        partitions::set_active_user(&conn, second.id).expect("the second account is active");

        let legacy = partitions::LEGACY_ONLY_ACCOUNT;
        let read = |key: &str| {
            [
                partitions::resolve_credential_for_user(&store, legacy, key),
                partitions::resolve_credential_for_user_owner_aware(&store, legacy, key),
            ]
            .map(|read| read.expect("read").map(|secret| secret.to_string()))
        };
        assert_eq!(
            read(shared),
            [
                Some("owner-password".to_string()),
                Some("owner-password".to_string())
            ]
        );
        assert_eq!(
            read(second_only),
            [None, None],
            "the vault copy is the second account's"
        );
        assert_eq!(
            read(migrated),
            [
                Some("migrated-owner-password".to_string()),
                Some("migrated-owner-password".to_string())
            ]
        );

        let token = "oauth_googledrive_legacy-profile";
        partitions::store_credential_for_user(&store, first.id, token, "oauth", "first-token")
            .expect("the owner's token row");
        partitions::mirror_credential_for_user_typed(&store, legacy, token, "oauth", "refreshed")
            .expect("the refreshed token's mirror");
        assert_eq!(
            partitions::get_user_credential_for(&conn, &root_key, first.id, token)
                .expect("the owner's row")
                .map(|secret| secret.to_string())
                .as_deref(),
            Some("refreshed"),
            "the refresh reaches the row the owner's readers prefer"
        );
        assert_eq!(
            partitions::get_user_credential_for(&conn, &root_key, second.id, token)
                .expect("the second account's rows"),
            None
        );
    }

    /// Two accounts hold a direct-auth profile under one id, each with its
    /// own host and its own `server_<id>` password. The connection captures
    /// the first; the second is activated between the profile read and the
    /// credential read. Both reads stay the first account's (never one
    /// account's host with the other's password), and through the
    /// production `create_via_factory` the connection is refused before any
    /// host is contacted: neither account's server sees a connection.
    #[test]
    fn a_switch_between_the_profile_and_credential_reads_mixes_nothing_and_refuses() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        // A process-global vault, session and environment: its own process.
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::a_switch_between_the_profile_and_credential_reads_mixes_nothing_and_refuses",
        ) {
            return;
        }

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("factory-owner-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("factory-owner-test-pass", None).expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // One listener per account's host, counting every connection.
        let listen = || {
            runtime.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let counter = hits.clone();
                tokio::spawn(async move {
                    while let Ok((_stream, _)) = listener.accept().await {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
                (port, hits)
            })
        };
        let (first_port, first_hits) = listen();
        let (second_port, second_hits) = listen();
        for (user, port, password) in [
            (first.id, first_port, "first-password"),
            (second.id, second_port, "second-password"),
        ] {
            let profile = serde_json::json!({
                "id": "shared-profile", "name": "Shared", "protocol": "ftp",
                "server": "127.0.0.1", "port": port, "username": "u",
            });
            partitions::replace_server_profiles_for(&mut conn, &root_key, user, &[profile])
                .expect("store the account's profile");
            partitions::store_credential_for_user(
                &store,
                user,
                "server_shared-profile",
                "server",
                password,
            )
            .expect("store the account's password");
        }
        let config = CloudConfig {
            protocol_type: "ftp".into(),
            server_profile: "Shared".into(),
            server_profile_id: Some("shared-profile".into()),
            ..CloudConfig::default()
        };

        // What `create_cloud_connection` captures before its first read.
        let account = partitions::gui_account_snapshot().expect("capture account");
        assert_eq!(account.user, Some(first.id));
        let profile = saved_profile(&store, &config, account.user)
            .expect("profile read")
            .expect("the first account's profile");
        // The switch lands between the two reads.
        partitions::set_active_user(&conn, second.id).expect("switch to second");
        let creds = profile_creds(&store, &profile, account.user).expect("credential read");
        assert_eq!(creds.server, format!("127.0.0.1:{first_port}"));
        assert_eq!(creds.password, "first-password");
        // An unbound read would have answered for the second account.
        let unbound = saved_profile(&store, &config, None)
            .expect("unbound read")
            .expect("the active account's profile");
        assert_eq!(unbound["port"], second_port);

        // A partition that lacks the row: the shared vault holds a secret
        // under the same key, which only the legacy owner may read.
        store
            .store("server_vault-only", "vault-password")
            .expect("store in the shared vault");
        assert!(
            account_credential(&store, Some(second.id), "server_vault-only").is_none(),
            "another account's shared secret is not borrowed"
        );
        assert_eq!(
            account_credential(&store, Some(first.id), "server_vault-only")
                .as_deref()
                .map(String::as_str),
            Some("vault-password"),
            "the legacy owner still reads its own"
        );

        // The production path, with the switch already behind it.
        let refused = runtime.block_on(CONNECTING_ACCOUNT.scope(
            account.clone(),
            create_via_factory(&config, ProviderType::Ftp, account.user),
        ));
        let error = refused.err().expect("refused across the switch");
        assert!(error.contains("active account changed"), "{error}");
        runtime.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(50)).await });
        assert_eq!(first_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // T9 (2): the switch lands DURING the production call, between its
        // profile read and its credential read. Neither host is contacted.
        partitions::set_active_user(&conn, first.id).expect("back to first");
        let account = partitions::gui_account_snapshot().expect("capture account");
        let switch_to = second.id;
        BETWEEN_PROFILE_AND_CREDENTIAL_READS.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let conn = partitions::open_or_init_cli().expect("partition DB");
                partitions::set_active_user(&conn, switch_to).expect("switch during the call");
            }));
        });
        let refused = runtime.block_on(CONNECTING_ACCOUNT.scope(
            account.clone(),
            create_via_factory(&config, ProviderType::Ftp, account.user),
        ));
        assert!(
            BETWEEN_PROFILE_AND_CREDENTIAL_READS.with(|hook| hook.borrow().is_none()),
            "the switch ran"
        );
        let error = refused
            .err()
            .expect("refused across the switch during the call");
        assert!(error.contains("active account changed"), "{error}");
        runtime.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(50)).await });
        assert_eq!(first_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // T9 (1): a connection that began with no account reads as the legacy
        // owner only (`LEGACY_ONLY_ACCOUNT`), whatever is active by then. With
        // the second account active and holding its own profile, credential
        // and token, every entry point given the reserved id answers none of
        // its data and writes none of it; an entry point not taught about the
        // id finds no account and refuses, never reading the active one.
        let legacy = partitions::LEGACY_ONLY_ACCOUNT;
        partitions::store_credential_for_user(
            &store,
            second.id,
            "oauth_second",
            "oauth",
            "second-token",
        )
        .expect("the second account's token");
        let second_before = (
            partitions::list_server_profiles_for(&conn, &root_key, second.id).expect("profiles"),
            partitions::get_user_credential_for(
                &conn,
                &root_key,
                second.id,
                "server_shared-profile",
            )
            .expect("credential")
            .map(|secret| secret.to_string()),
            partitions::get_user_credential_for(&conn, &root_key, second.id, "oauth_second")
                .expect("token")
                .map(|secret| secret.to_string()),
        );
        assert_eq!(second_before.1.as_deref(), Some("second-password"));
        // Taught: the legacy stores.
        let legacy_profiles =
            partitions::mcp_list_server_profiles(&store, Some(legacy)).unwrap_or_default();
        assert!(
            legacy_profiles.iter().all(|p| p["port"] != second_port),
            "{legacy_profiles:?}"
        );
        for read in [
            partitions::resolve_credential_for_user(&store, legacy, "server_shared-profile"),
            partitions::resolve_credential_for_user_owner_aware(
                &store,
                legacy,
                "server_shared-profile",
            ),
            partitions::resolve_credential_for_user(&store, legacy, "oauth_second"),
        ] {
            let value = read.unwrap_or_default().map(|secret| secret.to_string());
            assert_ne!(value.as_deref(), Some("second-password"));
            assert_ne!(value.as_deref(), Some("second-token"));
        }
        assert_eq!(
            partitions::credential_owner_and_fallback(Some(legacy)).unwrap(),
            (None, true)
        );
        assert_eq!(
            partitions::private_token_user(Some(legacy), "oauth").unwrap(),
            None
        );
        assert!(partitions::mirror_credential_for_user_typed(
            &store,
            legacy,
            "oauth_second",
            "oauth",
            "mirrored"
        )
        .is_ok());
        // Not taught: no account with that id, a refusal.
        assert!(partitions::get_user_credential_for(
            &conn,
            &root_key,
            legacy,
            "server_shared-profile"
        )
        .map_or(true, |found| found.is_none()));
        assert!(
            partitions::list_server_profiles_for(&conn, &root_key, legacy)
                .map_or(true, |found| found.is_empty())
        );
        assert!(partitions::store_credential_for_user(
            &store,
            legacy,
            "oauth_second",
            "oauth",
            "written"
        )
        .is_err());
        assert!(partitions::ensure_credential_user_unlocked(legacy).is_err());
        assert!(partitions::snapshot_credential_for_user(&store, legacy, "oauth_second").is_err());
        assert!(partitions::list_user_credential_ids_for(&conn, legacy)
            .map_or(true, |ids| ids.is_empty()));
        assert!(
            partitions::get_user_setting_for(&conn, &root_key, legacy, "sync")
                .map_or(true, |found| found.is_none())
        );
        // The second account's data is as it was.
        let second_after = (
            partitions::list_server_profiles_for(&conn, &root_key, second.id).expect("profiles"),
            partitions::get_user_credential_for(
                &conn,
                &root_key,
                second.id,
                "server_shared-profile",
            )
            .expect("credential")
            .map(|secret| secret.to_string()),
            partitions::get_user_credential_for(&conn, &root_key, second.id, "oauth_second")
                .expect("token")
                .map(|secret| secret.to_string()),
        );
        assert_eq!(second_after, second_before);
        // The production factory path, begun with no account: nothing of the
        // active second account is read, so its host is not contacted.
        let refused =
            runtime.block_on(create_via_factory(&config, ProviderType::Ftp, Some(legacy)));
        assert!(refused.is_err());
        runtime.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(50)).await });
        assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        drop(runtime);
        CredentialStore::clear_cache();
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(value) => std::env::set_var("AEROFTP_USER_PASSPHRASE", value),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    #[tokio::test]
    async fn google_drive_without_permission_id_warns_that_cleanup_receipts_are_disabled() {
        let warnings = crate::providers::CallWarnings::default();
        let mut provider = GoogleDriveProvider::new(GoogleDriveConfig::new("cid", "csec"));
        provider.set_connected_account_for_test(None);
        warnings
            .scope(async {
                warn_google_drive_without_cleanup_identity(&provider);
                provider.set_connected_account_for_test(Some("permission-one"));
                warn_google_drive_without_cleanup_identity(&provider);
            })
            .await;
        let messages = warnings.take();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("permissionId"));
        assert!(messages[0].contains("cleanup receipts are disabled"));
    }

    #[tokio::test]
    async fn opened_yandex_and_oauth_use_authenticated_identity_and_preserve_unknown_as_none() {
        use std::sync::{Arc, Mutex};
        let user = Arc::new(Mutex::new(
            serde_json::json!({"uid":"uid-one","login":"display"}),
        ));
        let state = user.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let user = state.clone();
                async move { axum::Json(serde_json::json!({"user":user.lock().unwrap().clone()})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let profile = serde_json::json!({"id":"same-slot","initialPath":"/"});
        let oauth = OAuthApp {
            client_id: "app".into(),
            client_secret: "not-persisted".into(),
            profile_id: "same-slot".into(),
            region: None,
            root: Some("/".into()),
            overlay_binding: serde_json::Value::Null,
        };
        let open =
            |url: &str| YandexDiskProvider::new("token".into(), None).with_test_api_base(url);
        let first = open_yandex_oauth(open(&endpoint), "same-slot", Some(&profile), "/cloud/")
            .await
            .unwrap();
        assert!(first.identity.is_some());
        assert_eq!(first.provider.account_email().as_deref(), Some("display"));
        assert_eq!(
            first.provider.sync_namespace_identity().as_deref(),
            Some("uid-one")
        );
        let generic = opened_oauth(first.provider, &oauth);
        assert!(generic.identity.is_some());
        *user.lock().unwrap() = serde_json::json!({"uid":"uid-two","login":"display"});
        let second = open_yandex_oauth(open(&endpoint), "same-slot", Some(&profile), "/cloud/")
            .await
            .unwrap();
        assert_ne!(second.identity, first.identity);
        assert_ne!(
            opened_oauth(second.provider, &oauth).identity,
            generic.identity
        );
        *user.lock().unwrap() = serde_json::json!({"uid":"","login":"durable"});
        let durable_first =
            open_yandex_oauth(open(&endpoint), "same-slot", Some(&profile), "/cloud/")
                .await
                .unwrap();
        let durable_second =
            open_yandex_oauth(open(&endpoint), "same-slot", Some(&profile), "/cloud/")
                .await
                .unwrap();
        assert_ne!(
            durable_first.provider.sync_namespace_identity(),
            durable_second.provider.sync_namespace_identity()
        );
        assert_eq!(durable_second.identity, durable_first.identity);
        let first_generic = opened_oauth(durable_first.provider, &oauth).identity;
        let second_generic = opened_oauth(durable_second.provider, &oauth).identity;
        assert_eq!(second_generic, first_generic);
        *user.lock().unwrap() = serde_json::Value::Null;
        let unknown = open_yandex_oauth(open(&endpoint), "same-slot", Some(&profile), "/cloud/")
            .await
            .unwrap();
        assert!(unknown.identity.is_none());
        assert!(opened_oauth(unknown.provider, &oauth).identity.is_none());
        server.abort();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn direct_factory_keeps_durable_identity_for_compatibility_providers() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "cloud_provider_factory::tests::direct_factory_keeps_durable_identity_for_compatibility_providers",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("factory-durable-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("factory-durable-test-pass", None)
            .expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let user = partitions::cli_get_active_user(&store)
            .expect("active user")
            .expect("fixture account")
            .id;

        let app = axum::Router::new()
            .route(
                "/api/account/info",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "status": 200,
                        "result": {"email": "actual@example.test"}
                    }))
                }),
            )
            .route(
                "/v1_1/actual/usage",
                axum::routing::get(|| async { axum::Json(serde_json::json!({})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for profile in ["filelu-compat", "cloudinary-compat", "proton-compat"] {
            partitions::store_credential_for_user(
                &store,
                user,
                &format!("server_{profile}"),
                "server",
                &serde_json::json!({
                    "server": origin,
                    "username": "key",
                    "password": "secret"
                })
                .to_string(),
            )
            .expect("store provider credential");
        }

        crate::providers::filelu::set_api_origin_override_for_test(Some(origin.clone()));
        let filelu_config = CloudConfig {
            protocol_type: "filelu".into(),
            server_profile: "filelu-compat".into(),
            remote_folder: "/".into(),
            ..CloudConfig::default()
        };
        let first = create_via_factory(&filelu_config, ProviderType::FileLu, Some(user))
            .await
            .unwrap();
        let second = create_via_factory(&filelu_config, ProviderType::FileLu, Some(user))
            .await
            .unwrap();
        assert!(first.identity.is_some());
        assert_eq!(first.identity, second.identity);
        crate::providers::filelu::set_api_origin_override_for_test(None);

        crate::providers::cloudinary::set_api_origin_override_for_test(Some(format!(
            "{origin}/v1_1/actual"
        )));
        let cloudinary_config = CloudConfig {
            protocol_type: "cloudinary".into(),
            server_profile: "cloudinary-compat".into(),
            remote_folder: "/".into(),
            connection_params: serde_json::json!({"cloud_name": "actual"}),
            ..CloudConfig::default()
        };
        let first = create_via_factory(&cloudinary_config, ProviderType::Cloudinary, Some(user))
            .await
            .unwrap();
        let second = create_via_factory(&cloudinary_config, ProviderType::Cloudinary, Some(user))
            .await
            .unwrap();
        assert!(first.identity.is_some());
        assert_eq!(first.identity, second.identity);
        crate::providers::cloudinary::set_api_origin_override_for_test(None);

        #[cfg(unix)]
        {
            let script = crate::providers::proton::link_reconnect_shim(temporary.path());
            std::fs::write(temporary.path().join("constant-email"), b"").unwrap();
            std::env::set_var("AEROFTP_PROTON_CLI", &script);
            let proton_config = CloudConfig {
                protocol_type: "proton".into(),
                server_profile: "proton-compat".into(),
                remote_folder: "/".into(),
                ..CloudConfig::default()
            };
            let first = create_via_factory(&proton_config, ProviderType::Proton, Some(user))
                .await
                .unwrap();
            let second = create_via_factory(&proton_config, ProviderType::Proton, Some(user))
                .await
                .unwrap();
            assert!(first.identity.is_some());
            assert_eq!(first.identity, second.identity);
            std::env::remove_var("AEROFTP_PROTON_CLI");
        }
        server.abort();
        CredentialStore::clear_cache();
    }

    /// A full URL is not split here: its authority keeps its port inside the
    /// URL, and the WebDAV builder reads that port or the separate port
    /// field (`WebDavConfig::opened_url`). Cutting the authority port off
    /// would connect `https://host:8443` to port 443 (review on #1712).
    #[test]
    fn test_parse_server_field_full_url_keeps_its_port() {
        for server in [
            "https://files.example:8443",
            "https://files.example:8443/dav",
            "http://[::1]:8080/dav",
            "davs://files.example:8443/dav",
        ] {
            assert_eq!(parse_server_field(server), (server.to_string(), None));
        }
    }

    /// Review on #1712 (thread 4905319356): the S3 builder reads its host
    /// once, so an S3 field is split once (`/dav:80:123` is the path
    /// `/dav:80` on port 123, as before this round) while the WebDAV builder,
    /// which reads the text again, keeps its nested suffix (`h:80/dav:123`).
    #[test]
    fn an_s3_server_field_is_split_once_and_a_webdav_one_keeps_its_nested_suffix() {
        for (server, host, port) in [
            (
                "gateway.example.test/dav:80:123",
                "gateway.example.test/dav:80",
                Some(123),
            ),
            (
                "gateway.example.test:80/dav:123",
                "gateway.example.test/dav:123",
                Some(80),
            ),
            (
                "gateway.example.test:9000",
                "gateway.example.test",
                Some(9000),
            ),
        ] {
            assert_eq!(
                parse_server_field_for(ProviderType::S3, server),
                (host.to_string(), port),
                "{server}"
            );
        }
        // The path the S3 requests use is the once-split one.
        let (host, port) =
            parse_server_field_for(ProviderType::S3, "gateway.example.test/dav:80:123");
        let config = crate::providers::ProviderConfig {
            name: "s3".to_string(),
            provider_type: ProviderType::S3,
            host,
            port,
            username: None,
            password: None,
            initial_path: None,
            extra: std::collections::HashMap::new(),
        };
        assert_eq!(
            crate::providers::types::s3_endpoint_and_path_style(&config)
                .0
                .as_deref(),
            Some("https://gateway.example.test:123/dav:80")
        );
        // Control: the WebDAV nested-suffix case stays intact.
        assert_eq!(
            parse_server_field_for(ProviderType::WebDav, "h.test:80/dav:123"),
            ("h.test:80/dav:123".to_string(), Some(80))
        );
        assert_eq!(
            parse_server_field_for(ProviderType::WebDav, "h.test/dav:80:123"),
            ("h.test/dav:80:123".to_string(), Some(123))
        );
    }

    #[test]
    fn test_parse_server_field_hostname_only() {
        let (host, port) = parse_server_field("nas.example.net");
        assert_eq!(host, "nas.example.net");
        assert_eq!(port, None);
    }

    #[test]
    fn test_parse_server_field_with_port() {
        let (host, port) = parse_server_field("nas.example.net:22");
        assert_eq!(host, "nas.example.net");
        assert_eq!(port, Some(22));
    }

    #[test]
    fn test_parse_server_field_webdav_path_no_port() {
        let (host, port) = parse_server_field("nas.example.net/user/dav");
        assert_eq!(host, "nas.example.net/user/dav");
        assert_eq!(port, None);
    }

    #[test]
    fn test_parse_server_field_webdav_port_after_path() {
        // CloudPanel bug: port appended after path
        let (host, port) = parse_server_field("nas.example.net/user/dav:80");
        assert_eq!(host, "nas.example.net/user/dav");
        assert_eq!(port, Some(80));
    }

    #[test]
    fn test_parse_server_field_webdav_port_after_host() {
        // Correct format: port after hostname before path
        let (host, port) = parse_server_field("nas.example.net:80/user/dav");
        assert_eq!(host, "nas.example.net/user/dav");
        assert_eq!(port, Some(80));
    }

    #[test]
    fn test_parse_server_field_ip_with_port() {
        let (host, port) = parse_server_field("192.168.1.100:2222");
        assert_eq!(host, "192.168.1.100");
        assert_eq!(port, Some(2222));
    }

    #[test]
    fn test_parse_server_field_ip_no_port() {
        let (host, port) = parse_server_field("192.168.1.100");
        assert_eq!(host, "192.168.1.100");
        assert_eq!(port, None);
    }

    // A3-07: IPv6 address support
    #[test]
    fn test_parse_server_field_ipv6_with_port() {
        let (host, port) = parse_server_field("[::1]:22");
        assert_eq!(host, "::1");
        assert_eq!(port, Some(22));
    }

    #[test]
    fn test_parse_server_field_ipv6_no_port() {
        let (host, port) = parse_server_field("[2001:db8::1]");
        assert_eq!(host, "2001:db8::1");
        assert_eq!(port, None);
    }

    #[test]
    fn test_parse_server_field_ipv6_full_with_port() {
        let (host, port) = parse_server_field("[fe80::1%25eth0]:8080");
        assert_eq!(host, "fe80::1%25eth0");
        assert_eq!(port, Some(8080));
    }

    /// AeroCloud's direct-auth builder ([`direct_provider_config`]) and
    /// AeroAgent ([`crate::ai_tools::agent_provider_type`]) split the server
    /// field ([`parse_server_field_for`]) and hand the port over apart. Swift,
    /// GitLab and Immich never read `ProviderConfig::port`
    /// (`host_carries_port`): routed through either reader, a field such as
    /// `gateway.test:8443/group/project` would reach the standard port, while
    /// the GUI connect, which keeps the field whole for them, reaches 8443.
    /// Neither reader dispatches them, so every surface opens the endpoint
    /// the GUI opens; a protocol added to either reader must first keep its
    /// port where its provider reads it. The AI worker
    /// (`worker_credentials::snapshot_from_record`) splits the field too, for
    /// S3 profiles only.
    #[test]
    fn no_reader_that_splits_the_server_field_opens_a_host_only_provider() {
        use crate::provider_commands::host_carries_port;
        let manifest = crate::connection_manifest::manifest();
        let tokens: Vec<&str> = manifest
            .protocols
            .iter()
            .flat_map(|spec| std::iter::once(&spec.token).chain(&spec.aliases))
            .chain(manifest.aliases.keys())
            .map(String::as_str)
            .collect();
        // The scan sees the three providers, so it is not vacuous.
        for token in ["swift", "gitlab", "immich"] {
            let kind = crate::connection_manifest::provider_type(token).expect(token);
            assert!(
                tokens.contains(&token) && host_carries_port(kind),
                "{token}"
            );
        }
        let mut dispatched = 0;
        for token in tokens {
            for (reader, kind) in [
                ("AeroCloud", direct_provider_type(token)),
                ("AeroAgent", crate::ai_tools::agent_provider_type(token)),
            ] {
                if let Some(kind) = kind {
                    dispatched += 1;
                    assert!(
                        !host_carries_port(kind),
                        "{reader} splits the server field of `{token}`, whose provider reads its port from the host alone"
                    );
                }
            }
        }
        assert!(dispatched >= 30, "{dispatched}");
    }

    /// Every existing Yandex Disk AeroCloud config is matched by this digest:
    /// a different value here changes every such identity, and each config
    /// would start a fresh index. The golden values were computed by hand from
    /// origin/main at 94dc427a7 (profile_root returning a String, the
    /// identity built from `profile.map(profile_root)`): the same canonical
    /// JSON array (compact, keys sorted, as `identity_digest` serializes it),
    /// SHA-256 in lowercase hex.
    #[test]
    fn yandex_identity_digest_is_unchanged_for_existing_configs() {
        let digest = |profile: Option<serde_json::Value>| {
            // The configs these digests stand for keep an absolute remote
            // folder (the wizard's `/cloud/`), so the identity keeps main's
            // trimmed root; the padded cases below are absolute ones too.
            let root = profile
                .as_ref()
                .map(|profile| identity_root(profile, "/cloud/"))
                .transpose()
                .unwrap();
            yandex_identity(
                "yd-1",
                root.as_deref(),
                "alice@example.com",
                &overlay_binding(profile.as_ref()),
            )
        };
        let cases = [
            (
                Some(serde_json::json!({ "initialPath": "/Photos" })),
                "94544ea7ca48f51c1a58de426f9141ec32db179928c78043c37106f48677ceb5",
            ),
            (
                Some(serde_json::json!({ "initialPath": "" })),
                "abed7ccfc7846c1bce6c605e172d58cae5014fca779db6025c259f7eea102ea7",
            ),
            (
                Some(serde_json::json!({
                    "initialPath": "/users/{username}/sync",
                    "username": "alice"
                })),
                "872e631de77d4cc85a77aadaf0892c9d7a0f2d2da709eefb18237b7e65f36713",
            ),
            (
                None,
                "c1f0f12f753dde975556797d5ea50e61d0dc4850ffedb24663a65435ddd27052",
            ),
            // Folders with edge spaces: main trimmed them, so their indexes
            // carry the trimmed root (the first one is `/Photos` above).
            (
                Some(serde_json::json!({ "initialPath": " /Photos " })),
                "94544ea7ca48f51c1a58de426f9141ec32db179928c78043c37106f48677ceb5",
            ),
            (
                Some(serde_json::json!({
                    "initialPath": "/users/{username}",
                    "username": "alice "
                })),
                "2ec264e82135bf84547c770bb336cfd1422d2a500246a806cea6384c73a3396d",
            ),
        ];
        for (profile, golden) in cases {
            assert_eq!(
                digest(profile.clone()),
                golden,
                "the Yandex Disk AeroCloud identity changed for {profile:?}: every existing \
                 config would get a new identity and start a fresh index"
            );
        }
    }

    fn root_ok(profile: serde_json::Value) -> String {
        profile_root(&profile).expect("a resolvable root")
    }

    #[test]
    fn a_slash_remote_folder_follows_the_root_only_where_slash_is_the_starting_folder() {
        let before =
            |protocol: &str| serde_json::json!({ "protocol": protocol, "initialPath": "/reports" });
        let after = |protocol: &str| serde_json::json!({ "protocol": protocol, "initialPath": "/reports " });
        // S3: `/` is the bucket prefix the root names, so a padded root is
        // another prefix and another identity; an unpadded one keeps main's.
        assert_ne!(
            identity_root(&before("s3"), "/").unwrap(),
            identity_root(&after("s3"), "/").unwrap()
        );
        assert_eq!(identity_root(&before("s3"), "/").unwrap(), "/reports");
        assert!(!remote_folder_is_root_independent("/", &before("s3")));
        // An absolute folder below `/` names its own prefix on S3 too.
        assert!(remote_folder_is_root_independent("/cloud/", &before("s3")));
        // WebDAV: `/` is the server root the connect keeps, the starting
        // folder as written.
        assert_ne!(
            identity_root(&before("webdav"), "/").unwrap(),
            identity_root(&after("webdav"), "/").unwrap()
        );
        assert_eq!(identity_root(&before("webdav"), "/").unwrap(), "/reports");
        assert!(!remote_folder_is_root_independent("/", &before("webdav")));
        // `/` is the container, bucket or server root everywhere else.
        for protocol in [
            "azure",
            "swift",
            "backblaze",
            "ftp",
            "ftps",
            "sftp",
            "scp",
            "cloudinary",
            "imagekit",
            "googledrive",
        ] {
            assert!(
                remote_folder_is_root_independent("/", &before(protocol)),
                "{protocol}"
            );
            assert_eq!(
                identity_root(&before(protocol), "/").unwrap(),
                identity_root(&after(protocol), "/").unwrap(),
                "{protocol}"
            );
        }
    }

    /// What a WebDAV `/` lists, on the wire: the connect keeps the starting
    /// folder as its server root, so two roots that differ by one space list
    /// two folders, and their identities differ with them.
    #[tokio::test]
    async fn a_webdav_slash_lists_the_root_the_identity_names() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A WebDAV server where every path is a folder; it records the path
        // of each PROPFIND.
        async fn dav_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let paths = seen.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let paths = paths.clone();
                    tokio::spawn(async move {
                        loop {
                            let mut request = Vec::new();
                            let mut block = [0u8; 4096];
                            let end = loop {
                                match stream.read(&mut block).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => request.extend_from_slice(&block[..n]),
                                }
                                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break i + 4;
                                }
                            };
                            let head = String::from_utf8_lossy(&request[..end]).to_string();
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            while request.len() < end + length {
                                match stream.read(&mut block).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => request.extend_from_slice(&block[..n]),
                                }
                            }
                            let mut words = head.split_whitespace();
                            let method = words.next().unwrap_or("").to_string();
                            let path = words.next().unwrap_or("/").to_string();
                            let reply = if method == "PROPFIND" {
                                paths.lock().unwrap().push(path.clone());
                                let body = format!(
                                    "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"
                                );
                                format!("HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                            } else {
                                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n"
                                    .to_string()
                            };
                            if stream.write_all(reply.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            (url, seen)
        }
        // The profile's root entered as the factory enters it, then the
        // config's remote folder `/`: the folder that `/` lists, and the path
        // of the last PROPFIND, the listing of `/`.
        async fn slash_on_webdav(initial: &str) -> (String, String) {
            folder_on_webdav(initial, "/").await
        }
        async fn folder_on_webdav(initial: &str, folder: &str) -> (String, String) {
            let (url, seen) = dav_server().await;
            let profile = serde_json::json!({ "protocol": "webdav", "initialPath": initial });
            let root = profile_root(&profile).unwrap();
            let config = ProviderConfig {
                name: "dav".into(),
                provider_type: ProviderType::WebDav,
                host: url,
                port: None,
                username: Some("u".into()),
                password: Some("p".into()),
                initial_path: Some(root.clone()),
                extra: HashMap::new(),
            };
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                let mut provider = crate::providers::ProviderFactory::create(&config).unwrap();
                provider.connect().await.unwrap();
                enter_profile_root(&mut *provider, Some(&root))
                    .await
                    .unwrap();
                // `cd` keeps an absolute folder other than `/` out of a
                // rooted connection (`path_violates_root`); AeroCloud then
                // reads it through `exists` and `list` (`cloud_service`'s
                // remote probe), which open it under the root.
                if folder == "/" {
                    provider.cd(folder).await.unwrap();
                } else {
                    assert!(provider.cd(folder).await.is_err(), "{folder}");
                }
                let here = provider.pwd().await.unwrap();
                provider.list(folder).await.unwrap();
                let listed = seen.lock().unwrap().last().cloned().unwrap();
                (here, listed)
            })
            .await
            .expect("the WebDAV exchange finished")
        }
        let (plain_here, plain_listed) = slash_on_webdav("/reports").await;
        let (padded_here, padded_listed) = slash_on_webdav("/reports ").await;
        assert_eq!(plain_here, "/reports");
        assert_eq!(padded_here, "/reports ");
        assert_ne!(plain_listed, padded_listed);
        assert!(plain_listed.starts_with("/reports"), "{plain_listed}");
        let identity = |initial: &str| {
            identity_root(
                &serde_json::json!({ "protocol": "webdav", "initialPath": initial }),
                "/",
            )
            .unwrap()
        };
        // Two folders, two identities; the unpadded one keeps main's form.
        assert_eq!(identity("/reports"), "/reports");
        assert_eq!(identity("/reports "), "/reports ");

        // CodeRabbit (CLI deep, #1574): an absolute remote folder is opened
        // under the root too, so `/cloud/` under two roots that differ by one
        // space is two folders on the wire, and two identities.
        let (_, plain_cloud) = folder_on_webdav("/reports", "/cloud/").await;
        let (_, padded_cloud) = folder_on_webdav("/reports ", "/cloud/").await;
        assert_ne!(plain_cloud, padded_cloud);
        assert!(plain_cloud.starts_with("/reports/cloud"), "{plain_cloud}");
        let cloud_identity = |initial: &str| {
            identity_root(
                &serde_json::json!({ "protocol": "webdav", "initialPath": initial }),
                "/cloud/",
            )
            .unwrap()
        };
        assert_ne!(cloud_identity("/reports"), cloud_identity("/reports "));
        assert_eq!(cloud_identity("/reports"), "/reports");
        // Without a root, an absolute folder does not move with it.
        assert!(remote_folder_is_root_independent(
            "/cloud/",
            &serde_json::json!({ "protocol": "webdav", "initialPath": "" })
        ));
        assert!(!remote_folder_is_root_independent(
            "/cloud/",
            &serde_json::json!({ "protocol": "webdav", "initialPath": "/reports" })
        ));
    }

    /// WebDAV's `/` follows the root now (`SLASH_IS_THE_STARTING_FOLDER`).
    /// A root without edge spaces keeps the identity main computed (main
    /// identified every profile by its trimmed root, which is this root), so
    /// no existing WebDAV index re-scans; only a padded root gets a new one.
    #[test]
    fn an_unpadded_webdav_slash_profile_keeps_main_identity() {
        let identity = |initial: &str| {
            let profile = serde_json::json!({
                "protocol": "webdav", "host": "dav.example.test", "username": "u",
                "initialPath": initial,
            });
            let config = ProviderConfig {
                name: "p".into(),
                provider_type: ProviderType::WebDav,
                host: "dav.example.test".into(),
                port: Some(443),
                username: Some("u".into()),
                password: None,
                initial_path: Some(identity_root(&profile, "/").unwrap()),
                extra: HashMap::new(),
            };
            resolved_target_identity(&config, &overlay_binding(Some(&profile)), Some("acct"))
                .unwrap()
        };
        assert_eq!(identity("/reports"), MAIN_WEBDAV_SLASH_IDENTITY);
        assert_ne!(identity("/reports "), MAIN_WEBDAV_SLASH_IDENTITY);
        assert_ne!(identity(" /reports"), MAIN_WEBDAV_SLASH_IDENTITY);
    }

    /// A provider whose connect sets the folder it reports without asking
    /// the server, as SFTP's does, and whose `cd` fails on a missing folder.
    struct Stands {
        here: String,
        folders: Vec<&'static str>,
        cds: Vec<String>,
    }

    #[async_trait::async_trait]
    impl StorageProvider for Stands {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "stands".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, _p: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            Ok(vec![])
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok(self.here.clone())
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.cds.push(path.to_string());
            let target = if path.starts_with('/') {
                path.to_string()
            } else {
                format!("{}/{path}", self.here.trim_end_matches('/'))
            };
            if !self.folders.contains(&target.as_str()) {
                return Err(ProviderError::NotFound(target));
            }
            self.here = target;
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _r: &str,
            _l: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download_to_bytes(&mut self, _r: &str) -> Result<Vec<u8>, ProviderError> {
            Ok(vec![])
        }
        async fn upload(
            &mut self,
            _l: &str,
            _r: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn mkdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _f: &str, _t: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(&mut self, _p: &str) -> Result<RemoteEntry, ProviderError> {
            Err(ProviderError::NotSupported("stat".into()))
        }
        async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
            Ok(0)
        }
        async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("stands".into())
        }
    }

    /// The connect fails on a root that is not there, also where the provider
    /// reports standing in it without having asked the server.
    #[tokio::test]
    async fn a_missing_root_fails_the_connect_where_the_provider_did_not_check() {
        let stands = |here: &str, folders: Vec<&'static str>| Stands {
            here: here.to_string(),
            folders,
            cds: Vec::new(),
        };
        // Absolute and relative, the provider standing "in" a deleted root.
        // (A relative root on SFTP, SCP, FTP and FTPS is `~/...`, placed by
        // its absolute path: `a_login_relative_profile_root_is_entered_once_under_the_login_folder`.)
        for (root, here) in [("/data/gone", "/data/gone"), ("docs", "/home/u")] {
            let mut provider = stands(here, vec!["/home/u", "/data"]);
            assert!(
                enter_profile_root(&mut provider, Some(root)).await.is_err(),
                "{root}"
            );
        }
        // Present: an absolute root is entered as written, which checks it
        // exists where the connect did not.
        let mut provider = stands("/data/set", vec!["/data/set"]);
        enter_profile_root(&mut provider, Some("/data/set"))
            .await
            .unwrap();
        assert_eq!(provider.cds, ["/data/set"]);
        // A provider that ignored the root and stands in its login folder.
        let mut provider = stands("/home/u", vec!["/home/u", "/home/u/docs"]);
        enter_profile_root(&mut provider, Some("docs"))
            .await
            .unwrap();
        assert_eq!(provider.cds, ["docs"]);
        assert_eq!(provider.here, "/home/u/docs");
    }

    /// An FTP profile whose root is relative (a leading space) is entered
    /// once (CodeRabbit 4575732643): the root is `~/ /reports`, placed under
    /// the login folder by its absolute path (#1568's `enter_profile_root`),
    /// so the session stands in `/home/u/ /reports`, never in the root again
    /// below itself.
    #[tokio::test]
    async fn an_ftp_relative_root_is_entered_once_then_confirmed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cwds = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = cwds.clone();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut cwd = "/home/u".to_string();
            write.write_all(b"220 ready\r\n").await.unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                let (verb, arg) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                let reply = match verb.to_ascii_uppercase().as_str() {
                    "USER" => "331 password\r\n".to_string(),
                    "PASS" => "230 logged in\r\n".to_string(),
                    "CWD" => {
                        seen.lock().unwrap().push(arg.to_string());
                        cwd = if arg.starts_with('/') {
                            arg.to_string()
                        } else {
                            format!("{cwd}/{arg}")
                        };
                        "250 ok\r\n".to_string()
                    }
                    "PWD" => format!("257 \"{cwd}\"\r\n"),
                    "FEAT" => "211-Features:\r\n211 End\r\n".to_string(),
                    "QUIT" => {
                        let _ = write.write_all(b"221 bye\r\n").await;
                        break;
                    }
                    _ => "200 ok\r\n".to_string(),
                };
                if write.write_all(reply.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let profile = serde_json::json!({ "protocol": "ftp", "initialPath": " /reports" });
        let root = profile_root(&profile).unwrap();
        let config = ProviderConfig {
            name: "relative".into(),
            provider_type: ProviderType::Ftp,
            host: "127.0.0.1".into(),
            port: Some(port),
            username: Some("u".into()),
            password: Some("p".into()),
            initial_path: Some(root.clone()),
            extra: HashMap::new(),
        };
        // Bounded: a reply the client does not expect must fail the test,
        // not hang the suite.
        let here = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let mut provider = crate::providers::ProviderFactory::create(&config).unwrap();
            provider.connect().await.unwrap();
            enter_profile_root(&mut *provider, Some(&root))
                .await
                .unwrap();
            provider.pwd().await.unwrap()
        })
        .await
        .expect("the FTP exchange finished");
        assert_eq!(root, "~/ /reports");
        assert_eq!(here, "/home/u/ /reports");
        assert!(
            !cwds
                .lock()
                .unwrap()
                .iter()
                .any(|cwd| cwd.ends_with(" /reports/ /reports")),
            "the root was entered again below itself: {:?}",
            cwds.lock().unwrap()
        );
    }

    /// A config without a saved profile names a folder the first pass makes,
    /// so the five providers that refuse a start folder that does not open
    /// connect without it. A profile's start folder stays in the connect.
    #[test]
    fn a_folder_the_first_pass_makes_does_not_refuse_the_connect() {
        let config = |provider_type| ProviderConfig {
            name: "p".into(),
            provider_type,
            host: String::new(),
            port: None,
            username: None,
            password: None,
            initial_path: Some("/AeroCloud".into()),
            extra: HashMap::new(),
        };
        let saved = serde_json::json!({ "initialPath": "/AeroCloud" });
        for provider_type in [
            ProviderType::Koofr,
            ProviderType::DrimeCloud,
            ProviderType::KDrive,
            ProviderType::Internxt,
            ProviderType::FileLu,
            ProviderType::Dosya,
        ] {
            let mut named = config(provider_type);
            assert_eq!(
                start_folder_to_enter_later(None, &mut named).as_deref(),
                Some("/AeroCloud"),
                "{provider_type:?}"
            );
            assert_eq!(named.initial_path, None, "{provider_type:?}");
            let mut profile = config(provider_type);
            assert_eq!(
                start_folder_to_enter_later(Some(&saved), &mut profile),
                None
            );
            assert_eq!(profile.initial_path.as_deref(), Some("/AeroCloud"));
        }
        let mut other = config(ProviderType::Sftp);
        assert_eq!(start_folder_to_enter_later(None, &mut other), None);
        assert_eq!(other.initial_path.as_deref(), Some("/AeroCloud"));
    }

    /// The factory connect enters the root once, through `enter_profile_root`
    /// (which the tests above run), with the root resolved before the connect.
    #[test]
    fn the_factory_connect_enters_the_root_once() {
        let source = include_str!("cloud_provider_factory.rs");
        let start = source.find("async fn create_via_factory(").unwrap();
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        assert_eq!(body.matches("enter_profile_root(").count(), 1, "{body}");
        assert!(
            body.contains("enter_profile_root(&mut *provider, Some(root))"),
            "{body}"
        );
        assert!(
            body.find("let root = profile.as_ref().map(profile_root).transpose()?;")
                < body.find(".connect()"),
            "the root is resolved before the connect"
        );
    }

    /// With no `remoteScope` the overlay sits at the starting folder as
    /// written, while the identity of an absolute remote folder keeps the root
    /// trimmed: `/reports ` and `/reports` were one identity for two encrypted
    /// folders. The anchor joins the identity only there, so an unpadded
    /// profile keeps main's identity byte for byte, and only a padded-root
    /// overlay profile gets a new one.
    #[test]
    fn a_padded_overlay_root_gets_its_own_identity_and_no_other_changes() {
        let profile = |initial: &str, overlay: serde_json::Value| {
            serde_json::json!({
                "protocol": "sftp", "host": "nas.example.test", "username": "u",
                "initialPath": initial, "aeroCryptOverlay": overlay,
            })
        };
        let overlay = serde_json::json!({ "enabled": true, "kind": "rclone-crypt" });
        let config = |profile: &serde_json::Value| ProviderConfig {
            name: "p".into(),
            provider_type: ProviderType::Sftp,
            host: "nas.example.test".into(),
            port: Some(22),
            username: Some("u".into()),
            password: None,
            initial_path: Some(identity_root(profile, "/cloud/").unwrap()),
            extra: HashMap::new(),
        };
        // As the factory builds it now, and as main built it (the binding alone).
        let now = |profile: &serde_json::Value| {
            let binding = overlay_binding(Some(profile));
            resolved_target_identity(
                &config(profile),
                &identity_overlay_binding(Some(profile), "/cloud/", &binding),
                Some("acct"),
            )
            .unwrap()
        };
        let main = |profile: &serde_json::Value| {
            resolved_target_identity(
                &config(profile),
                &overlay_binding(Some(profile)),
                Some("acct"),
            )
            .unwrap()
        };

        let plain = profile("/reports", overlay.clone());
        assert_eq!(now(&plain), main(&plain));
        assert_eq!(now(&plain), MAIN_PLAIN_OVERLAY_IDENTITY);
        // No overlay, or a scope of its own: unchanged whatever the padding.
        for unchanged in [
            profile("/reports ", serde_json::Value::Null),
            profile(
                "/reports ",
                serde_json::json!({ "enabled": true, "remoteScope": "/crypt" }),
            ),
        ] {
            assert_eq!(now(&unchanged), main(&unchanged), "{unchanged}");
        }
        // Padded roots: a new identity each, never shared with another folder.
        let identities: Vec<String> = ["/reports", "/reports ", " /reports", "/reports  "]
            .into_iter()
            .map(|initial| now(&profile(initial, overlay.clone())))
            .collect();
        let distinct: std::collections::HashSet<&String> = identities.iter().collect();
        assert_eq!(distinct.len(), identities.len(), "{identities:?}");
    }

    /// The identity follows the data path. With an absolute remote folder
    /// (or one under the SFTP login folder) the data path does not depend on
    /// the root (except on WebDAV, which opens an absolute folder under its
    /// root), so the identity keeps main's form (filled, trimmed, placed)
    /// and nobody re-indexes; with a relative or blank one the data path is
    /// the literal root plus that folder, so the identity carries the literal
    /// root. The data path is resolved as `cd` resolves it
    /// (`resolve_remote_path` from the entered root). The factory digests are
    /// the ones main computed, hashed by hand from main's
    /// `resolved_target_identity` (canonical JSON, SHA-256).
    #[test]
    fn identity_root_follows_the_data_path() {
        let opened = |profile: &serde_json::Value, remote: &str| {
            crate::providers::sftp::resolve_remote_path(
                &profile_root(profile).unwrap(),
                "/home/u",
                remote,
            )
        };
        // Root-independent remote folders: main's trimmed form. A profile
        // without `protocol` is FTP, which places a relative root under the
        // login folder (#1568), so the protocol is written where it matters.
        let absolute = [
            (
                serde_json::json!({ "protocol": "ftp", "initialPath": " /reports" }),
                "/cloud/",
                "/reports",
                "~/ /reports",
            ),
            (
                serde_json::json!({ "protocol": "sftp", "initialPath": "docs " }),
                "~/cloud",
                "~/docs",
                "~/docs ",
            ),
            (
                serde_json::json!({ "protocol": "sftp", "initialPath": " docs" }),
                "/cloud/",
                "~/docs",
                "~/ docs",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "  " }),
                "/cloud/",
                "/",
                "/",
            ),
        ];
        for (profile, remote, identity, root) in absolute {
            assert_eq!(
                identity_root(&profile, remote).unwrap(),
                identity,
                "{profile} {remote}"
            );
            assert_eq!(profile_root(&profile).unwrap(), root, "{profile}");
        }
        // Folders opened under the root: the literal root. `~/cloud` is
        // under the login folder only on SFTP and SCP. WebDAV opens an
        // absolute folder under its root too (`WebDavProvider::resolve_root`,
        // CodeRabbit CLI deep on #1574).
        for (profile, remote, identity) in [
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "/reports " }),
                "/cloud/",
                "/reports ",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": " /reports" }),
                "/cloud/",
                " /reports",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "/users/{username}", "username": "alice " }),
                "/cloud/",
                "/users/alice ",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "/reports " }),
                "cloud/",
                "/reports ",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "/reports " }),
                "",
                "/reports ",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "/reports " }),
                "~/cloud",
                "/reports ",
            ),
            (
                serde_json::json!({ "protocol": "webdav", "initialPath": "/users/{username}", "username": "alice " }),
                "cloud/",
                "/users/alice ",
            ),
        ] {
            assert_eq!(
                identity_root(&profile, remote).unwrap(),
                identity,
                "{profile} {remote:?}"
            );
        }

        // One profile whose folder is edited by one trailing space.
        let before = serde_json::json!({ "protocol": "webdav", "initialPath": "/reports" });
        let after = serde_json::json!({ "protocol": "webdav", "initialPath": "/reports " });
        // Absolute remote folder: WebDAV opens it under the root
        // (`a_webdav_slash_lists_the_root_the_identity_names` shows it on the
        // wire), so another data path and another identity.
        assert_ne!(
            identity_root(&before, "/cloud/").unwrap(),
            identity_root(&after, "/cloud/").unwrap()
        );
        // Relative remote folder: another data path, so another identity.
        assert_eq!(opened(&before, "cloud"), "/reports/cloud");
        assert_eq!(opened(&after, "cloud"), "/reports /cloud");
        assert_ne!(
            identity_root(&before, "cloud").unwrap(),
            identity_root(&after, "cloud").unwrap()
        );

        let config = |root: String| ProviderConfig {
            name: "padded".into(),
            provider_type: ProviderType::WebDav,
            host: "dav.example.test".into(),
            port: Some(443),
            username: Some("alice".into()),
            password: None,
            initial_path: Some(root),
            extra: HashMap::new(),
        };
        let binding = serde_json::Value::Null;
        for (folder, user, remote, golden) in [
            // An absolute remote folder under an unpadded root keeps main's
            // digest. A padded root names another folder on WebDAV (the
            // absolute folder is opened under it), so it gets its own.
            (
                "/reports",
                "alice",
                "/cloud/",
                "72d819bbedf5054f7aa4614af41d575cd609561d8f55569c693cca6827abbac9",
            ),
            (
                "/users/{username}",
                "alice",
                "/cloud/",
                "c2874d1d749ec91b678a2429a5b9c654c560f1d24667ed20b304ec5dcbdee950",
            ),
            // A relative remote folder under an unpadded root keeps main's
            // digest too: existing relative installs do not re-index.
            (
                "/reports",
                "alice",
                "cloud/",
                "72d819bbedf5054f7aa4614af41d575cd609561d8f55569c693cca6827abbac9",
            ),
        ] {
            let profile = serde_json::json!({
                "protocol": "webdav",
                "initialPath": folder,
                "username": user,
            });
            let root = identity_root(&profile, remote).unwrap();
            assert_eq!(
                resolved_target_identity(&config(root), &binding, Some("account-one")).unwrap(),
                golden,
                "the AeroCloud identity changed for {folder:?} with {remote:?}: the install would start a fresh index"
            );
        }
    }

    /// The Jianguoyun `dav` probe answer moves the folder the connect opens
    /// (`profile_root`): with no answer or "absent" an old-preset profile
    /// opens the account root `/`, with "present" it opens `/dav/`. The
    /// identity must move with the data path, or a sync baseline made for
    /// one folder is planned against the other under the same identity.
    #[test]
    fn identity_root_follows_the_settled_dav_answer() {
        let profile = |answer: Option<&str>| {
            let mut profile = serde_json::json!({
                "providerId": "jianguoyun",
                "protocol": "webdav",
                "host": "https://dav.jianguoyun.com/dav",
                "username": "a@b.c",
                "initialPath": "/dav/",
            });
            if let Some(answer) = answer {
                profile["jianguoyunDavFolder"] = serde_json::json!(answer);
            }
            profile
        };
        for remote in ["backup", "/cloud/", "/"] {
            let unknown = identity_root(&profile(None), remote).unwrap();
            let absent = identity_root(&profile(Some("absent")), remote).unwrap();
            let present = identity_root(&profile(Some("present")), remote).unwrap();
            assert_eq!(unknown, absent, "{remote}: no answer reads as absent");
            assert_ne!(unknown, present, "{remote}: the answer moves the data path");
            // Each identity names the root `profile_root` opens for that
            // answer, marked as settled.
            let mark = SETTLED_DAV_IDENTITY_MARK;
            let root = |answer| profile_root(&profile(answer)).unwrap();
            assert_eq!(unknown, format!("{}{mark}", root(None)), "{remote}");
            assert_eq!(
                present,
                format!("{}{mark}", root(Some("present"))),
                "{remote}"
            );
            // Before the probe the identity was the written `/dav/` while
            // the data path was the account root: no settled identity is
            // that one, so an account-root baseline never plans `/dav/`.
            for settled in [&unknown, &present] {
                assert_ne!(settled.as_str(), "/dav/", "{remote}");
            }
        }
    }

    /// The cases of `src/shared/username-template-cases.json`, which the
    /// frontend's `resolveUsernameTemplate` and the setup wizard pass too:
    /// both sides insert the user name into the same folder name.
    #[test]
    fn the_username_fills_the_folder_as_the_frontend_fills_it() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/username-template-cases.json"
        ))
        .unwrap();
        let template = table["pathTemplate"].as_str().unwrap();
        // A null path is a user name that cannot fill the template (blank,
        // `/`, `.`, `..`, or the placeholder itself): the overlay anchor keeps
        // the template as written, and the AeroCloud root refuses it rather
        // than name a folder after the placeholder (#1565's rule).
        for case in table["cases"].as_array().unwrap() {
            let username = case["user"].as_str().unwrap();
            let expected = case["path"].as_str().unwrap_or(template);
            let starting = serde_json::json!({
                "protocol": "webdav",
                "initialPath": template,
                "username": username,
            });
            match case["path"].as_str() {
                Some(path) => assert_eq!(profile_root(&starting).as_deref(), Ok(path), "{case}"),
                None => assert!(profile_root(&starting).is_err(), "{case}"),
            }
            let bound = serde_json::json!({
                "protocol": "webdav",
                "initialPath": "/",
                "username": username,
                "aeroCryptOverlay": { "remoteScope": template },
            });
            assert_eq!(
                crate::crypt_overlay_provider::profile_overlay_scope(&bound),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn profile_root_is_the_starting_folder_with_the_username_resolved() {
        assert_eq!(root_ok(serde_json::json!({})), "/");
        // Spaces alone are the server root, as the setup wizard reads them;
        // spaces around a name are part of it, under the login folder on
        // FTP (the default protocol).
        assert_eq!(root_ok(serde_json::json!({ "initialPath": "  " })), "/");
        assert_eq!(
            root_ok(serde_json::json!({ "initialPath": " docs " })),
            "~/ docs "
        );
        assert_eq!(
            root_ok(serde_json::json!({ "initialPath": "/var/www" })),
            "/var/www"
        );
        assert_eq!(
            root_ok(serde_json::json!({
                "initialPath": "/files/{username}/",
                "username": "ale"
            })),
            "/files/ale/"
        );
        // SFTP, SCP, FTP and FTPS open a relative folder under the login
        // folder, so the root stays in `~/...` form until the session places it.
        for protocol in ["sftp", "scp", "ftp", "ftps"] {
            assert_eq!(
                root_ok(serde_json::json!({ "protocol": protocol, "initialPath": "docs" })),
                "~/docs"
            );
            assert_eq!(
                root_ok(serde_json::json!({ "protocol": protocol, "initialPath": "/srv" })),
                "/srv"
            );
            assert_eq!(
                root_ok(serde_json::json!({ "protocol": protocol, "initialPath": "~/v" })),
                "~/v"
            );
        }
        // Elsewhere a relative folder keeps its meaning.
        assert_eq!(
            root_ok(serde_json::json!({ "protocol": "webdav", "initialPath": "docs" })),
            "docs"
        );
        // A profile that omits `protocol` is FTP, the connect-path default:
        // `docs` opens under the login folder, so the root stays `~/docs`.
        assert_eq!(
            root_ok(serde_json::json!({ "initialPath": "docs" })),
            "~/docs"
        );
    }

    /// The `docs/docs` defect end to end on a scripted FTP server: the
    /// profile root stays `~/docs`, the connect opens `/home/u/docs`, and
    /// `enter_profile_root` enters that same absolute folder once, never
    /// `docs` again below it.
    #[tokio::test]
    async fn a_login_relative_profile_root_is_entered_once_under_the_login_folder() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    if write.write_all(b"220 ready\r\n").await.is_err() {
                        return;
                    }
                    let mut cwd = "/home/u".to_string();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let (cmd, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                        let reply = match cmd.to_uppercase().as_str() {
                            "USER" => "331 password please\r\n".to_string(),
                            "PASS" => "230 logged in\r\n".to_string(),
                            "PWD" => format!("257 \"{cwd}\" is current\r\n"),
                            "CWD" => {
                                let target = if argument.starts_with('/') {
                                    argument.to_string()
                                } else {
                                    format!("{}/{argument}", cwd.trim_end_matches('/'))
                                };
                                if target == "/home/u" || target == "/home/u/docs" {
                                    cwd = target;
                                    "250 Directory changed\r\n".to_string()
                                } else {
                                    "550 Failed to change directory.\r\n".to_string()
                                }
                            }
                            "FEAT" => "211-Features:\r\n UTF8\r\n211 End\r\n".to_string(),
                            "QUIT" => {
                                let _ = write.write_all(b"221 bye\r\n").await;
                                return;
                            }
                            _ => "200 ok\r\n".to_string(),
                        };
                        if write.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let profile = serde_json::json!({ "protocol": "ftp", "initialPath": "docs" });
        let root = profile_root(&profile).unwrap();
        assert_eq!(root, "~/docs");
        let mut provider = crate::providers::FtpProvider::new(crate::providers::FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: crate::providers::FtpTlsMode::None,
            verify_cert: false,
            initial_path: Some(root.clone()),
            trust_pasv_address: false,
        });
        provider.connect().await.unwrap();
        // The connect opened the placed folder, not `docs` below the login one.
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/docs");
        // `enter_profile_root` resolves `~/docs` and enters the absolute
        // folder: the session stays, it does not descend into `docs/docs`.
        let placed = enter_profile_root(&mut provider, Some(&root))
            .await
            .unwrap();
        assert_eq!(placed.as_deref(), Some("/home/u/docs"));
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/docs");
    }

    /// A scripted FTP server logged in at `/home/u` that resolves `CWD`
    /// arguments the way a server does, `..` included, and opens only the
    /// listed folders.
    async fn scripted_login_ftp(folders: &'static [&'static str], answers_login_pwd: bool) -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        fn resolve(cwd: &str, argument: &str) -> String {
            let mut parts: Vec<&str> = if argument.starts_with('/') {
                Vec::new()
            } else {
                cwd.split('/').filter(|p| !p.is_empty()).collect()
            };
            for part in argument.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    part => parts.push(part),
                }
            }
            format!("/{}", parts.join("/"))
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    if write.write_all(b"220 ready\r\n").await.is_err() {
                        return;
                    }
                    let mut cwd = "/home/u".to_string();
                    let mut pwd_calls = 0;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let (cmd, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                        let reply = match cmd.to_uppercase().as_str() {
                            "USER" => "331 password please\r\n".to_string(),
                            "PASS" => "230 logged in\r\n".to_string(),
                            "PWD" => {
                                pwd_calls += 1;
                                if !answers_login_pwd && pwd_calls == 1 {
                                    "500 PWD refused\r\n".to_string()
                                } else {
                                    format!("257 \"{cwd}\" is current\r\n")
                                }
                            }
                            "CWD" => {
                                let target = resolve(&cwd, argument);
                                if target == "/home/u" || folders.contains(&target.as_str()) {
                                    cwd = target;
                                    "250 Directory changed\r\n".to_string()
                                } else {
                                    "550 Failed to change directory.\r\n".to_string()
                                }
                            }
                            "FEAT" => "211-Features:\r\n UTF8\r\n211 End\r\n".to_string(),
                            "QUIT" => {
                                let _ = write.write_all(b"221 bye\r\n").await;
                                return;
                            }
                            _ => "200 ok\r\n".to_string(),
                        };
                        if write.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    async fn connected_ftp(port: u16, root: &str) -> crate::providers::FtpProvider {
        let mut provider = crate::providers::FtpProvider::new(crate::providers::FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: crate::providers::FtpTlsMode::None,
            verify_cert: false,
            initial_path: Some(root.to_string()),
            trust_pasv_address: false,
        });
        provider.connect().await.unwrap();
        provider
    }

    /// A profile root opens the folder the connect opens: a root with `..`
    /// (valid for a profile, refused only as an overlay scope) is resolved by
    /// the server from the login folder, and a root of spaces alone is the
    /// server root the wizard saved the remote folder against: the connect
    /// opens no folder named by spaces, which need not exist. The placed path
    /// is what the target identity carries.
    #[tokio::test]
    async fn profile_roots_open_the_folder_the_connect_opens() {
        let port = scripted_login_ftp(&["/home/u/docs", "/home/u/shared"], true).await;

        let root = profile_root(
            &serde_json::json!({ "protocol": "ftp", "initialPath": "docs/../shared" }),
        )
        .unwrap();
        assert_eq!(root, "~/docs/../shared");
        let mut provider = connected_ftp(port, &root).await;
        let placed = enter_profile_root(&mut provider, Some(&root))
            .await
            .unwrap();
        assert_eq!(placed.as_deref(), Some("/home/u/shared"));
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/shared");

        // Repeated slashes after `~` name the same folder the connect opened,
        // not `/docs/../shared` at the server root.
        let root = profile_root(
            &serde_json::json!({ "protocol": "ftp", "initialPath": "~//docs/../shared" }),
        )
        .unwrap();
        assert_eq!(root, "~//docs/../shared");
        let mut provider = connected_ftp(port, &root).await;
        let placed = enter_profile_root(&mut provider, Some(&root))
            .await
            .unwrap();
        assert_eq!(placed.as_deref(), Some("/home/u/shared"));
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/shared");

        let root =
            profile_root(&serde_json::json!({ "protocol": "ftp", "initialPath": "  " })).unwrap();
        assert_eq!(root, "/");
        let mut provider = connected_ftp(port, &root).await;
        let placed = enter_profile_root(&mut provider, Some(&root))
            .await
            .unwrap();
        assert_eq!(placed, None);
        assert_eq!(provider.pwd().await.unwrap(), "/home/u");

        // A server that did not report its login folder (no post-login `PWD`,
        // or a Windows drive path) still opens a relative start folder: the
        // connect sent it relative from the login folder, and the root is the
        // folder the session reports, not a refusal.
        let port = scripted_login_ftp(&["/home/u/docs", "/home/u/shared"], false).await;
        for (initial, opened) in [
            ("docs", "/home/u/docs"),
            ("docs/../shared", "/home/u/shared"),
        ] {
            let root =
                profile_root(&serde_json::json!({ "protocol": "ftp", "initialPath": initial }))
                    .unwrap();
            let mut provider = connected_ftp(port, &root).await;
            assert_eq!(provider.login_folder_hint(), None);
            let placed = enter_profile_root(&mut provider, Some(&root))
                .await
                .unwrap();
            assert_eq!(placed.as_deref(), Some(opened), "{initial}");
            assert_eq!(provider.pwd().await.unwrap(), opened, "{initial}");
        }
    }

    /// A relative start whose `..` is isolated by a backslash is refused
    /// before `CWD`. The login folder was not reported, so the argument is
    /// relative and `\` is a separator. A forward-slash `..` in the same
    /// situation stays a profile root and is covered above.
    #[tokio::test]
    async fn a_relative_start_with_a_backslash_parent_is_refused() {
        let port = scripted_login_ftp(&["/home/u/docs"], false).await;
        let mut provider = crate::providers::FtpProvider::new(crate::providers::FtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: "u".to_string(),
            password: "p".to_string().into(),
            tls_mode: crate::providers::FtpTlsMode::None,
            verify_cert: false,
            initial_path: Some("foo\\..\\outside".to_string()),
            trust_pasv_address: false,
        });
        let err = provider.connect().await.expect_err("backslash parent");
        match err {
            crate::providers::ProviderError::InvalidPath(message) => {
                assert!(message.contains("backslash"), "{message}");
            }
            other => panic!("expected InvalidPath, got {other:?}"),
        }
    }

    /// The endpoint names where a connection goes, not how it logs in: a
    /// changed password or key passphrase is the same endpoint, a changed
    /// host, port, user, starting folder or option is another one.
    #[test]
    fn the_endpoint_fingerprint_leaves_the_secrets_out() {
        let base = ProviderConfig {
            name: "nas".to_string(),
            provider_type: ProviderType::Sftp,
            host: "nas.example".to_string(),
            port: Some(22),
            username: Some("u".to_string()),
            password: Some("pw".to_string()),
            initial_path: Some("~/docs".to_string()),
            extra: HashMap::from([
                ("key_passphrase".to_string(), "secret".to_string()),
                ("private_key_path".to_string(), "/k".to_string()),
                ("profile_id".to_string(), "srv".to_string()),
            ]),
        };
        let fingerprint = endpoint_fingerprint(&base);
        let mut secrets = base.clone();
        secrets.password = Some("other".to_string());
        secrets
            .extra
            .insert("key_passphrase".to_string(), "other".to_string());
        secrets
            .extra
            .insert("private_key_path".to_string(), "/other".to_string());
        secrets
            .extra
            .insert("access_token".to_string(), "t".to_string());
        assert_eq!(endpoint_fingerprint(&secrets), fingerprint);
        type Edit = (&'static str, fn(&mut ProviderConfig));
        let edits: [Edit; 6] = [
            ("host", |c| c.host = "other.example".to_string()),
            ("port", |c| c.port = Some(2222)),
            ("user", |c| c.username = Some("v".to_string())),
            ("starting folder", |c| {
                c.initial_path = Some("~/other".to_string())
            }),
            ("protocol", |c| c.provider_type = ProviderType::Scp),
            ("option", |c| {
                c.extra.insert("base_path".to_string(), "/dav".to_string());
            }),
        ];
        for (what, edit) in edits {
            let mut edited = base.clone();
            edit(&mut edited);
            assert_ne!(endpoint_fingerprint(&edited), fingerprint, "{what}");
        }
    }

    /// One profile, one start folder: the AeroCloud root reads it by the
    /// rule the CLI connect, `pwd`, the agent connect and MCP read it with
    /// (`profile_start_folder`), and the overlay anchor is that folder when
    /// the binding names none. The identity keeps the folder as saved, so an
    /// index made before the rule does not start over.
    #[test]
    fn the_aerocloud_root_opens_the_start_folder_of_the_shared_rule() {
        for (initial, root) in [
            ("/remote.php/dav/files/alice/", "/"),
            ("/remote.php/dav/files/{username}", "/"),
            (
                "/remote.php/dav/files/alice/Docs",
                "/remote.php/dav/files/alice/Docs",
            ),
        ] {
            let profile = serde_json::json!({
                "protocol": "webdav",
                "providerId": "murena",
                "username": "alice",
                "initialPath": initial,
                "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt" },
            });
            assert_eq!(profile_root(&profile).unwrap(), root, "{initial}");
            assert_eq!(
                crate::profile_loader::profile_start_folder(&profile),
                root,
                "{initial}"
            );
            assert_eq!(
                crate::crypt_overlay_provider::profile_overlay_scope(&profile),
                root,
                "{initial}"
            );
            let saved =
                crate::connection_manifest::expand_username_in_path(initial, "alice").unwrap();
            for remote_folder in ["/Sync", "Sync", ""] {
                assert_eq!(
                    identity_root(&profile, remote_folder).unwrap(),
                    saved,
                    "{initial} {remote_folder:?}"
                );
            }
        }
    }

    /// The old Jianguoyun preset saved `/dav/` under a server URL already
    /// ending in `/dav`: AeroCloud opens a plain profile at the root, as the
    /// CLI and the GUI do, and keeps `/dav/` for a profile with an encrypted
    /// folder bound, where its overlay is anchored. Under a server URL without
    /// that path, `/dav` is a folder of its own.
    #[test]
    fn an_old_preset_jianguoyun_aerocloud_root_follows_the_binding() {
        for (host, bound, root) in [
            ("https://dav.jianguoyun.com/dav", false, "/"),
            ("https://dav.jianguoyun.com/dav", true, "/dav/"),
            ("https://dav.jianguoyun.com", false, "/dav/"),
            ("https://dav.jianguoyun.com", true, "/dav/"),
        ] {
            let mut profile = serde_json::json!({
                "protocol": "webdav",
                "providerId": "jianguoyun",
                "host": host,
                "initialPath": "/dav/",
            });
            if bound {
                profile["aeroCryptOverlay"] =
                    serde_json::json!({ "enabled": true, "kind": "rclone-crypt" });
            }
            assert_eq!(profile_root(&profile).unwrap(), root, "{host} {bound}");
            assert_eq!(
                crate::profile_loader::profile_start_folder(&profile),
                root,
                "{host} {bound}"
            );
            if bound {
                assert_eq!(
                    crate::crypt_overlay_provider::profile_overlay_scope(&profile),
                    root,
                    "{host}"
                );
            }
        }
    }

    /// The saved answer that the account has a real top-level `dav` folder
    /// keeps `/dav` as the AeroCloud root too, the same reading the connect
    /// gets; "absent" and a missing answer read the old-preset root.
    #[test]
    fn a_real_dav_folder_is_the_aerocloud_root() {
        let profile = |field: Option<&str>| {
            let mut profile = serde_json::json!({
                "protocol": "webdav",
                "providerId": "jianguoyun",
                "host": "https://dav.jianguoyun.com/dav",
                "initialPath": "/dav/",
            });
            if let Some(field) = field {
                profile["jianguoyunDavFolder"] = serde_json::json!(field);
            }
            profile
        };
        assert_eq!(profile_root(&profile(None)).unwrap(), "/");
        assert_eq!(profile_root(&profile(Some("absent"))).unwrap(), "/");
        assert_eq!(profile_root(&profile(Some("present"))).unwrap(), "/dav/");
    }

    /// AeroCloud reads its root from the shared case table like every other
    /// reader: the user name as stored, or the template when it is refused.
    #[test]
    fn profile_root_fills_the_username_from_the_shared_table() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/username-template-cases.json"
        ))
        .unwrap();
        let template = table["pathTemplate"].as_str().unwrap();
        for case in table["cases"].as_array().unwrap() {
            let user = case["user"].as_str().unwrap();
            let got =
                profile_root(&serde_json::json!({ "initialPath": template, "username": user }));
            match case["path"].as_str() {
                Some(expected) => assert_eq!(
                    got,
                    profile_root(&serde_json::json!({ "initialPath": expected })),
                    "{user:?}"
                ),
                // A root that cannot be filled is refused, never synced as a
                // folder named after the placeholder.
                None => assert_eq!(
                    got,
                    Err(crate::connection_manifest::USERNAME_TEMPLATE_UNRESOLVED.to_string()),
                    "{user:?}"
                ),
            }
        }
    }

    #[test]
    fn connection_extra_carries_the_profile_options() {
        let profile = serde_json::json!({
            "id": "srv_b2",
            "name": "B2",
            "options": { "bucket": "photos" }
        });

        let (extra, _) = connection_extra(
            Some(&profile),
            ProviderType::Backblaze,
            "",
            &serde_json::Value::Null,
        );

        assert_eq!(
            extra.get("bucket").map(String::as_str),
            Some("photos"),
            "the bucket of the saved profile must reach the provider"
        );
        assert_eq!(extra.get("profile_id").map(String::as_str), Some("srv_b2"));
    }

    #[test]
    fn connection_extra_maps_azure_container_and_sftp_key_options() {
        let azure = serde_json::json!({
            "id": "srv_az",
            "name": "Azure",
            "options": { "bucket": "backups" }
        });
        let (extra, _) = connection_extra(
            Some(&azure),
            ProviderType::Azure,
            "account",
            &serde_json::Value::Null,
        );
        assert_eq!(
            extra.get("container").map(String::as_str),
            Some("backups"),
            "Azure stores its container as bucket"
        );

        let sftp = serde_json::json!({
            "id": "srv_sftp",
            "name": "NAS",
            "options": {
                "privateKeyPath": "~/.ssh/aerocloud_ed25519",
                "keyPassphrase": "secret"
            }
        });
        let (extra, _) = connection_extra(
            Some(&sftp),
            ProviderType::Sftp,
            "nas.example.net",
            &serde_json::Value::Null,
        );
        assert_eq!(
            extra.get("private_key_path").map(String::as_str),
            Some("~/.ssh/aerocloud_ed25519")
        );
        assert_eq!(
            extra.get("key_passphrase").map(String::as_str),
            Some("secret")
        );
    }

    #[test]
    fn connection_extra_lets_legacy_params_win_but_never_the_profile_id() {
        let profile = serde_json::json!({
            "id": "srv_1",
            "name": "NAS",
            "options": { "private_key_path": "~/.ssh/profile_key" }
        });
        let params = serde_json::json!({
            "private_key_path": "/tmp/explicit_key",
            "profile_id": "srv_other",
            "port": 2222
        });

        let (extra, _) = connection_extra(Some(&profile), ProviderType::Sftp, "nas", &params);

        assert_eq!(
            extra.get("private_key_path").map(String::as_str),
            Some("/tmp/explicit_key")
        );
        assert_eq!(extra.get("port").map(String::as_str), Some("2222"));
        assert_eq!(
            extra.get("profile_id").map(String::as_str),
            Some("srv_1"),
            "a param must not redirect the per-profile token lookup"
        );
    }

    #[test]
    fn connection_extra_signs_s3_with_the_region_the_endpoint_names() {
        let wasabi = serde_json::json!({
            "id": "srv_1",
            "providerId": "wasabi",
            "options": { "bucket": "b", "endpoint": "https://s3.eu-central-1.wasabisys.com" }
        });
        let custom = serde_json::json!({
            "id": "srv_2",
            "providerId": "wasabi",
            "options": { "bucket": "b", "endpoint": "https://s3.example.com" }
        });
        let stale = serde_json::json!({ "region": "us-east-1" });
        let moved = serde_json::json!({
            "region": "us-east-1",
            "endpoint": "https://s3.eu-west-1.wasabisys.com"
        });
        for (profile, host, params, expected) in [
            (Some(&wasabi), "", &stale, "eu-central-1"),
            (Some(&wasabi), "", &moved, "eu-west-1"),
            (
                None,
                "s3.eu-central-2.wasabisys.com:443",
                &stale,
                "eu-central-2",
            ),
            // A host that names no region keeps the param.
            (Some(&custom), "", &stale, "us-east-1"),
            (None, "s3.example.com", &stale, "us-east-1"),
        ] {
            let (extra, _) = connection_extra(profile, ProviderType::S3, host, params);
            assert_eq!(
                extra.get("region").map(String::as_str),
                Some(expected),
                "{host} {params}"
            );
        }
    }

    /// 4.3.1 signed an imported Akamai profile with its stored region, so the
    /// history of its folders names that one, or none when none was stored.
    #[test]
    fn a_saved_akamai_profile_keeps_the_sync_target_of_4_3_1() {
        let host = "de-fra-1.linodeobjects.com";
        let identity = |extra: HashMap<String, String>| {
            let config = ProviderConfig {
                name: "aerocloud".into(),
                provider_type: ProviderType::S3,
                host: host.into(),
                port: Some(443),
                username: Some("access-id".into()),
                password: None,
                initial_path: Some("/AeroCloud".into()),
                extra,
            };
            resolved_target_identity(&config, &serde_json::Value::Null, None).unwrap()
        };
        let none = serde_json::json!({});
        for (stored, params, target) in [
            (Some("us-east-1"), &none, Some("us-east-1")),
            (None, &none, None),
            (Some("de-fra-1"), &none, Some("de-fra-1")),
            (
                Some("us-east-1"),
                &serde_json::json!({ "region": "de-fra-1" }),
                Some("de-fra-1"),
            ),
        ] {
            let mut options = serde_json::json!({
                "bucket": "b", "endpoint": "https://de-fra-1.linodeobjects.com"
            });
            if let Some(region) = stored {
                options["region"] = region.into();
            }
            let profile = serde_json::json!({
                "id": "srv_1", "providerId": "linode-object-storage", "options": options
            });
            let (extra, _) = connection_extra(Some(&profile), ProviderType::S3, host, params);
            assert_eq!(
                extra.get("region").map(String::as_str),
                Some("de-fra-1"),
                "{stored:?} {params}"
            );
            let mut before = extra.clone();
            before.remove(S3_TARGET_REGION_META_KEY);
            before.remove("region");
            if let Some(region) = target {
                before.insert("region".to_string(), region.to_string());
            }
            assert_eq!(identity(extra), identity(before), "{stored:?} {params}");
        }
    }

    /// The region is part of the sync target, so signing with the endpoint's
    /// must not turn a config that already syncs into a new target.
    #[test]
    fn connection_extra_keeps_the_sync_target_when_it_corrects_the_s3_region() {
        let host = "s3.eu-central-1.wasabisys.com";
        let profile = serde_json::json!({
            "id": "srv_1",
            "providerId": "wasabi",
            "options": { "bucket": "b", "endpoint": "https://s3.eu-central-1.wasabisys.com" }
        });
        let identity = |extra: HashMap<String, String>| {
            let config = ProviderConfig {
                name: "aerocloud".into(),
                provider_type: ProviderType::S3,
                host: host.into(),
                port: Some(443),
                username: Some("access-id".into()),
                password: None,
                initial_path: Some("/AeroCloud".into()),
                extra,
            };
            resolved_target_identity(&config, &serde_json::Value::Null, None).unwrap()
        };
        for (profile, params) in [
            (Some(&profile), serde_json::json!({ "region": "us-east-1" })),
            (
                Some(&profile),
                serde_json::json!({ "region": "eu-central-1" }),
            ),
            (
                None,
                serde_json::json!({ "bucket": "b", "region": "us-east-1" }),
            ),
            (None, serde_json::json!({ "bucket": "b" })),
        ] {
            let (extra, _) = connection_extra(profile, ProviderType::S3, host, &params);
            assert_eq!(
                extra.get("region").map(String::as_str),
                Some("eu-central-1"),
                "{params}"
            );
            // What the same config recorded before: the params over the profile.
            let mut before = match profile {
                Some(profile) => {
                    crate::profile_loader::profile_connection_extra(profile, ProviderType::S3, host)
                        .0
                }
                None => HashMap::new(),
            };
            for (key, value) in params.as_object().unwrap() {
                before.insert(key.clone(), value.as_str().unwrap().to_string());
            }
            assert_eq!(identity(extra), identity(before), "{params}");
        }
    }

    #[test]
    fn connection_extra_without_a_profile_is_the_params() {
        let params = serde_json::json!({ "bucket": "legacy", "port": "21" });

        let (extra, host) = connection_extra(None, ProviderType::S3, "s3.example.com", &params);

        assert_eq!(host, "s3.example.com");
        assert_eq!(extra.len(), 2);
        assert_eq!(extra.get("bucket").map(String::as_str), Some("legacy"));
    }

    /// Live survey of the AeroCloud connect path against every saved profile of
    /// the vault the test binary reads, built as the setup wizard stores it: the
    /// profile name, the profile's protocol and no connection params, because
    /// the profile is the only source of the connection. The remote folder is
    /// the profile's starting folder, where every other surface connects, so a
    /// failure here is the AeroCloud path and not a folder the sync would
    /// create. Each profile goes through `create_cloud_provider`, the crypt
    /// overlay stack the sync applies, and a read-only list of the AeroCloud
    /// base (the overlay folder, else the profile folder), which a bound
    /// overlay must decrypt. Nothing is written remotely.
    ///
    /// `AEROFTP_LIVE_AEROCLOUD_PROFILES` (comma separated names) narrows the run.
    /// For the production vault, build the crate without debug assertions:
    /// `cargo test --config 'profile.test.package.aeroftp.debug-assertions=false'`.
    ///
    /// A native AeroCrypt binding is reported SKIP, not tested: a test build
    /// derives AeroCrypt keys with reduced Argon2 parameters (`cfg(test)` in
    /// `crypto.rs` and the `aerocrypt` crate), so it can never open a real
    /// vault. Those profiles need a run of the real app.
    #[tokio::test]
    #[ignore = "live: connects every saved profile of the vault the binary reads"]
    async fn live_aerocloud_connects_saved_profiles() {
        use crate::credential_store::CredentialStore;
        use std::time::Duration;

        assert_eq!(CredentialStore::init().expect("open the vault"), "OK");
        let store = CredentialStore::from_cache().expect("the vault is open");
        let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)
            .expect("list the saved profiles");
        let only: Option<Vec<String>> = std::env::var("AEROFTP_LIVE_AEROCLOUD_PROFILES")
            .ok()
            .map(|v| v.split(',').map(|s| s.trim().to_string()).collect());

        let mut rows = Vec::new();
        for profile in &profiles {
            let name = profile.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let protocol = profile
                .get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("ftp");
            if only.as_ref().is_some_and(|o| !o.iter().any(|n| n == name)) {
                continue;
            }
            if crate::crypt_overlay_provider::profile_crypt_overlay_kind(profile)
                == Some("aerocrypt")
            {
                rows.push((protocol.to_string(), name.to_string(), None));
                continue;
            }
            let config = CloudConfig {
                enabled: true,
                cloud_name: "live survey".to_string(),
                server_profile: name.to_string(),
                server_profile_id: profile
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                protocol_type: protocol.to_string(),
                connection_params: serde_json::json!({}),
                remote_folder: profile
                    .get("aeroCryptOverlay")
                    .filter(|o| o.get("enabled").and_then(|v| v.as_bool()) == Some(true))
                    .and_then(|o| o.get("remoteScope"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| profile_root(profile).expect("a resolvable root")),
                ..CloudConfig::default()
            };
            let outcome = tokio::time::timeout(Duration::from_secs(90), async {
                let opened = create_cloud_connection(&config).await?;
                let account = opened
                    .reads_account()
                    .ok_or("the connection captured no account")?;
                let mut provider = opened.provider;
                // A `~/...` remote folder is placed under the login folder on
                // this connect, as the sync cycles do, before the overlay
                // wraps the provider and the listing reads it.
                let resolution = crate::cloud_service::ProfileResolution::for_captured_connection(
                    Some(&store),
                    &config,
                    opened.profile_id.clone(),
                    opened.account.as_ref(),
                )?;
                let remote_folder = crate::cloud_service::anchor_login_relative_remote_folder(
                    &mut *provider,
                    &config,
                    &resolution,
                    Some(&store),
                    opened.endpoint.as_deref(),
                )
                .await?
                .unwrap_or_else(|| config.remote_folder.clone());
                let mut provider = crate::crypt_overlay_provider::build_aerocloud_overlay_stack(
                    provider,
                    opened
                        .profile_id
                        .as_deref()
                        .or(config.server_profile_id.as_deref()),
                    name,
                    &store,
                    account,
                )
                .await?;
                let listed = provider
                    .list(&remote_folder)
                    .await
                    .map_err(|e| e.to_string());
                let _ = provider.disconnect().await;
                listed.map(|entries| entries.len())
            })
            .await
            .unwrap_or_else(|_| Err("timed out after 90 s".to_string()));
            rows.push((protocol.to_string(), name.to_string(), Some(outcome)));
        }

        rows.sort();
        let mut failed = Vec::new();
        for (protocol, name, outcome) in &rows {
            match outcome {
                None => {
                    eprintln!("SKIP  {protocol:<14} {name}: AeroCrypt keys need a non-test build")
                }
                Some(Ok(n)) => eprintln!("OK    {protocol:<14} {name} ({n} entries)"),
                Some(Err(e)) => {
                    eprintln!("FAIL  {protocol:<14} {name}: {e}");
                    failed.push(format!("{protocol} '{name}': {e}"));
                }
            }
        }
        assert!(!rows.is_empty(), "no saved profile matched");
        assert!(
            failed.is_empty(),
            "AeroCloud could not connect {} of {} saved profiles:\n{}",
            failed.len(),
            rows.len(),
            failed.join("\n")
        );
    }
}
