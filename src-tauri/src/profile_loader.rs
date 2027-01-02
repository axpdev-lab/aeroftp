//! Shared profile option normalization and S3 preset defaults.
//!
//! Historically duplicated between the Tauri binary, the CLI binary, and the
//! MCP pool. Keeping the logic in a single module prevents drift (see the
//! 2026-04-17 study: MCP failed to extract S3 bucket because its copy of this
//! logic was incomplete).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::ProviderType;
use std::collections::HashMap;

pub const S3_PROVIDER_ID_META_KEY: &str = "_aeroftp_s3_provider_id";
pub const S3_ENDPOINT_SOURCE_META_KEY: &str = "_aeroftp_s3_endpoint_source";
pub const S3_REGION_SOURCE_META_KEY: &str = "_aeroftp_s3_region_source";
/// The region an S3 config named in its sync target before the one of its
/// endpoint replaced it for signing; blank when it named none. The bucket is
/// the same, so the target keeps the old name and with it the sync history
/// made under it.
pub const S3_TARGET_REGION_META_KEY: &str = "_aeroftp_s3_target_region";
pub const S3_PATH_STYLE_SOURCE_META_KEY: &str = "_aeroftp_s3_path_style_source";

/// Per-profile vault key for an imported AWS STS session token (AWS-11).
/// Stored in the encrypted vault rather than `options.sessionToken` so the
/// secret never crosses into the webview or plaintext profile metadata.
pub fn aws_session_token_vault_key(profile_id: &str) -> String {
    format!("aws_session_token_{profile_id}")
}

/// The inline S3 session token of `options` without stripping it: a
/// non-empty camelCase `sessionToken` wins, snake_case `session_token` is
/// the fallback (the same precedence as
/// [`crate::extract_and_strip_inline_s3_session_token`]). Shared by the
/// backup export, the bridge export injection and the agent connect path,
/// so every surface resolves a conflicting pair identically instead of
/// depending on map iteration order.
pub fn inline_s3_session_token(options: Option<&serde_json::Value>) -> Option<String> {
    let opts = options.and_then(|v| v.as_object())?;
    let pick = |key: &str| {
        opts.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    pick("sessionToken").or_else(|| pick("session_token"))
}

/// Owner-aware vault read for `aws_session_token_<id>`.
///
/// When `user_id` is `Some(uid)`, reads strictly from `uid`'s partition
/// (falling back to the shared vault only when `uid` is the legacy owner).
/// When `user_id` is `None`, reads for the active user via the same
/// owner-aware rule so another user sharing a profile id never receives a
/// token from the shared vault.
pub fn resolve_vault_s3_session_token_owner_aware(
    store: &crate::credential_store::CredentialStore,
    user_id: Option<i64>,
    key: &str,
) -> Result<Option<String>, String> {
    let resolved = match user_id {
        Some(uid) => {
            crate::user_partitions::resolve_credential_for_user_owner_aware(store, uid, key)
        }
        None => crate::user_partitions::resolve_active_credential_owner_aware(store, key),
    }?;
    Ok(resolved
        .map(|secret| secret.to_string())
        .filter(|s| !s.trim().is_empty()))
}

/// [`resolve_vault_s3_session_token_owner_aware`] for a caller that CAPTURED
/// the account alongside the profile read. A captured `Some(uid)` reads that
/// account's partition; a captured `None` (legacy read) is checked legacy-only:
/// it reads the legacy vault keys and fails closed with `ACCOUNT_CHANGED` if an
/// account has become active since the capture, so the newly active account's
/// token is never served to a caller that captured no account (matching the
/// checked legacy password read). Callers that did NOT capture an account and
/// mean "the active one" keep using
/// [`resolve_vault_s3_session_token_owner_aware`].
pub fn resolve_vault_s3_session_token_captured(
    store: &crate::credential_store::CredentialStore,
    user_id: Option<i64>,
    key: &str,
) -> Result<Option<String>, String> {
    let resolved = match user_id {
        Some(uid) => {
            crate::user_partitions::resolve_credential_for_user_owner_aware(store, uid, key)
        }
        None => crate::user_partitions::resolve_legacy_only_credential_checked(store, key),
    }?;
    Ok(resolved
        .map(|secret| secret.to_string())
        .filter(|s| !s.trim().is_empty()))
}

/// Populate `extra["session_token"]` for an S3 connection from the vault when
/// neither the connect form nor a launch URL already provided one. Explicit
/// session tokens always take precedence.
///
/// Fails closed with `Err` if reading the vault fails, or if
/// `requires_stored_token` is `true` (an STS profile marked
/// `hasStoredSessionToken: true`) and no usable token is present in the vault.
pub fn inject_vault_s3_session_token<F>(
    provider_type: ProviderType,
    profile_id: Option<&str>,
    requires_stored_token: bool,
    extra: &mut HashMap<String, String>,
    lookup: F,
) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<Option<String>, String>,
{
    if provider_type != ProviderType::S3 {
        return Ok(());
    }
    if extra
        .get("session_token")
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(());
    }
    let Some(id) = profile_id.map(str::trim).filter(|s| !s.is_empty()) else {
        if requires_stored_token {
            return Err(
                "This S3 profile requires a saved AWS session token, but has no profile id to look it up"
                    .to_string(),
            );
        }
        return Ok(());
    };
    let key = aws_session_token_vault_key(id);
    match lookup(&key)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(token) => {
            extra.insert("session_token".to_string(), token);
            Ok(())
        }
        None if requires_stored_token => Err(
            "The saved AWS session token for this profile is missing from the vault; re-import or update the profile credentials"
                .to_string(),
        ),
        None => Ok(()),
    }
}

/// Normalize camelCase profile option keys from the GUI to snake_case keys
/// expected by the provider factory.
pub fn normalize_profile_option_key(key: &str) -> &str {
    match key {
        "tlsMode" => "tls_mode",
        // WebDAV HTTP/HTTPS toggle introduced for local bridges (Filen Desktop,
        // MEGAcmd). The GUI stores the user's choice as `options.webdavScheme`
        // and maps it to `tls_mode` only inside `App.tsx` before calling
        // `provider_connect`. Without this normalization, every other surface
        // that reads a saved profile (CLI, MCP pool, future schedulers) would
        // silently fall back to the auto-scheme heuristic in WebDavConfig and
        // ignore the user's explicit HTTP/HTTPS pick.
        "webdavScheme" => "tls_mode",
        // FTPS profiles imported from WinSCP / FileZilla before their
        // importers wrote `tlsMode` carry the mode as `ftpsMode`, which no
        // connection read: an explicit site on port 21 was opened as implicit.
        "ftpsMode" => "tls_mode",
        "verifyCert" => "verify_cert",
        // FTP passive data address opt-in (#1506 Requested 188).
        "trustPasvAddress" => "trust_pasv_address",
        // Swift: the GUI stores `options.allowCleartextStorage`; the provider
        // reads `allow_cleartext_storage_endpoint`. Without this line a saved
        // profile loaded outside the GUI keeps the camelCase key, the provider
        // sees nothing and fails closed, so a working profile stops connecting.
        "allowCleartextStorage" => "allow_cleartext_storage_endpoint",
        // S3: same shape as the Swift line above, and here for the same reason.
        // The GUI stores `options.allowCleartextEndpoint`; `S3Config` reads
        // `allow_cleartext_endpoint`. Without this line a profile loaded outside
        // the GUI keeps the camelCase key, the consent is not seen, and a
        // deployment the user already accepted stops connecting from the CLI.
        "allowCleartextEndpoint" => "allow_cleartext_endpoint",
        "pathStyle" => "path_style",
        "accountName" => "account_name",
        "accessKey" => "access_key",
        "sasToken" => "sas_token",
        "pcloudRegion" => "region",
        // GitHub and GitLab forms save the branch override as `githubBranch`,
        // while both provider configs read `extra["branch"]`.
        "githubBranch" => "branch",
        // S3 STS temporary credentials / AssumeRole (issue #301). The GUI
        // persists these in `options` as camelCase; CLI / MCP / schedulers load
        // the same profile through here, so they must map to the snake_case
        // keys that `S3Config::from_provider_config` reads from `extra`.
        "sessionToken" => "session_token",
        "roleArn" => "role_arn",
        "roleExternalId" => "role_external_id",
        "roleSessionName" => "role_session_name",
        "roleDurationSeconds" => "role_duration_seconds",
        // MFA serial is a persisted identifier; the one-time MFA token code is
        // never persisted (the GUI strips it before save), so it has no key here.
        "roleMfaSerial" => "role_mfa_serial",
        other => other,
    }
}

/// Mechanical camelCase to snake_case. Pure ASCII: non-alpha chars are
/// preserved as-is. Already-snake keys pass through unchanged.
fn camel_to_snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Canonical option key for `ProviderConfig.extra`.
///
/// The alias table runs first, because some GUI keys are not a mechanical
/// transform of the provider key (`webdavScheme` is `tls_mode`,
/// `allowCleartextStorage` is `allow_cleartext_storage_endpoint`,
/// `pcloudRegion` is `region`). Keys the table does not know are then
/// converted from camelCase to snake_case, so a GUI-shaped
/// `privateKeyPath` still lands as `private_key_path`. Already-snake keys
/// pass through unchanged.
///
/// Agent session, AI tools, CLI and MCP all go through here. Two of those
/// used to have their own tables and knew none of the aliases, so a
/// saved WebDAV `webdavScheme` or Swift `allowCleartextStorage` arrived
/// under the wrong key and the provider ignored it.
pub fn canonicalize_profile_option_key(key: &str) -> String {
    let aliased = normalize_profile_option_key(key);
    if aliased != key {
        aliased.to_string()
    } else {
        camel_to_snake_case(key)
    }
}

/// Hosted Nextcloud presets whose WebDAV root profiles saved as start folder.
/// Held equal to `NEXTCLOUD_ROOT_PRESETS` in `src/utils/legacyStartFolder.ts`.
const NEXTCLOUD_ROOT_PRESETS: &[&str] = &[
    "tabdigital",
    "tabdigital-webdav",
    "felicloud",
    "felicloud-webdav",
    "murena",
    "nextcloud",
];

/// A folder that repeats the Nextcloud WebDAV root of a hosted Nextcloud
/// preset (`/remote.php/dav/files/<user>`) is the root, `/`: profiles saved
/// while the Felicloud, TAB.DIGITAL (and briefly Murena) presets still
/// carried a `basePath` kept it both in the host URL and in `initialPath`,
/// and the provider joined them into a doubled URL. A subfolder below the
/// root, or any other provider, is kept as written.
fn strip_legacy_nextcloud_webdav_root(path: &str, provider_id: &str, username: &str) -> String {
    // Blank is read trimmed; the path is compared with the username as stored.
    if !NEXTCLOUD_ROOT_PRESETS.contains(&provider_id) || username.trim().is_empty() {
        return path.to_string();
    }
    if path.trim_end_matches('/') == format!("/remote.php/dav/files/{username}") {
        return "/".to_string();
    }
    path.to_string()
}

/// The path of a server URL (`https://dav.jianguoyun.com/dav` gives
/// `/dav`), `""` when it has none.
fn server_url_path(host: &str) -> &str {
    let host = host.trim();
    let after_scheme = match host.find("://") {
        Some(i) if !host[..i].contains(['/', '?', '#']) => &host[i + 3..],
        _ => host,
    };
    let path = after_scheme
        .find('/')
        .map_or("", |start| &after_scheme[start..]);
    path.find(['?', '#']).map_or(path, |end| &path[..end])
}

/// A Jianguoyun start folder `/dav` under a server URL that already ends in
/// `/dav`: the old preset carried `/dav/` both as the server path and as the
/// start folder, so such a profile asks for `/dav/dav/`, a folder the
/// account does not have (measured live on 2026-12-08: the account root
/// holds `Cloud/` and the default folder, no `dav/`, and the released CLI
/// fails to list the start folder of such a profile). It is the root. A
/// profile that keeps its written start folder (`keep_written`: an encrypted
/// folder is bound, or the server said the account has a real `dav` folder,
/// `jianguoyun_dav_folder::keeps_written_start`) keeps `/dav` as written, so
/// it goes on writing where it wrote before; `/dav/projects`, or `/dav`
/// under a server URL without that path, is a folder of its own.
fn is_legacy_jianguoyun_dav(path: &str, provider_id: &str, host: &str, keep_written: bool) -> bool {
    !keep_written
        && provider_id == "jianguoyun"
        && path.trim_end_matches('/') == "/dav"
        && server_url_path(host)
            .trim_end_matches('/')
            .ends_with("/dav")
}

/// Whether a saved profile has an encrypted folder bound (an enabled
/// `aeroCryptOverlay`, either kind).
pub fn profile_overlay_bound(profile: &serde_json::Value) -> bool {
    profile
        .pointer("/aeroCryptOverlay/enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Where a saved profile opens and where its crypt overlay is bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartAndScope {
    /// The folder the connection opens: empty when the profile names none,
    /// where each caller keeps its own default (`/`, the provider's start).
    pub start: String,
    /// The folder the crypt overlay is bound to: empty when the profile names
    /// neither an overlay folder nor a start folder (the whole account).
    pub scope: String,
}

/// The start folder of a profile and the folder its crypt overlay is bound
/// to, from one rule, so the two never name one folder in two spellings.
/// `initial_path` and `remote_scope` come with `{username}` already filled;
/// empty means not set. The hosted Nextcloud WebDAV root is read as the root
/// whichever field names it ([`strip_legacy_nextcloud_webdav_root`]): the
/// profile form pins the overlay folder to the start folder when it saves
/// (#369), so the same root also arrives as `remoteScope`. The scope is
/// `remote_scope` when the binding names one, else the start folder.
///
/// Every reader goes through here: the CLI connect, `pwd` and agent connect,
/// the MCP pool, the AeroCloud root (`profile_root`) and the overlay anchor
/// (`profile_overlay_scope`). The GUI twin is `startAndScope` in
/// `src/utils/legacyStartFolder.ts`; both run the case table
/// `src/shared/start-and-scope-cases.json`. A Jianguoyun `/dav` that the
/// server URL already names is the root too, unless the profile keeps its
/// written start folder (`keep_written`, [`is_legacy_jianguoyun_dav`]); any
/// other folder is kept as written. `host` is the profile's server URL.
pub fn start_and_scope(
    initial_path: &str,
    remote_scope: &str,
    provider_id: &str,
    username: &str,
    host: &str,
    keep_written: bool,
) -> StartAndScope {
    let read = |path: &str| {
        if is_legacy_jianguoyun_dav(path, provider_id, host, keep_written) {
            "/".to_string()
        } else {
            strip_legacy_nextcloud_webdav_root(path, provider_id, username)
        }
    };
    let start = read(initial_path);
    let scope = if remote_scope.is_empty() {
        start.clone()
    } else {
        read(remote_scope)
    };
    StartAndScope { start, scope }
}

/// [`start_and_scope`] of a saved profile: its `initialPath` and its
/// binding's `remoteScope`, each with the `{username}` template filled with
/// the user name as stored, never trimmed. A user name that cannot fill the
/// template leaves it as written, so the placeholder still shows where the
/// folder is used (the connect refuses it, `cli_username_template`).
pub fn profile_start_and_scope(profile: &serde_json::Value) -> StartAndScope {
    let text = |pointer: &str| {
        profile
            .pointer(pointer)
            .and_then(|v| v.as_str())
            .unwrap_or("")
    };
    let username = text("/username");
    let filled = |value: &str| {
        crate::connection_manifest::expand_username_in_path(value, username)
            .unwrap_or_else(|_| value.to_string())
    };
    start_and_scope(
        &filled(text("/initialPath")),
        &filled(text("/aeroCryptOverlay/remoteScope")),
        text("/providerId"),
        username,
        text("/host"),
        crate::jianguoyun_dav_folder::keeps_written_start(profile),
    )
}

/// Whether a saved profile matches [`is_legacy_jianguoyun_dav`] with only an
/// encrypted folder bound as "keep written", whatever
/// `jianguoyunDavFolder` says: the connect then asks the server whether a
/// real `dav` folder exists (`jianguoyun_dav_folder::settle_before_connect`).
/// Only a WebDAV profile is probed: the answer is a WebDAV `stat` on `/dav`,
/// and a record of another protocol that happens to carry the Jianguoyun
/// provider id (an edited `.aeroftp` import) would store a WebDAV answer its
/// connection never uses, or worse move its start folder (review on #1712).
pub(crate) fn profile_needs_jianguoyun_dav_probe(profile: &serde_json::Value) -> bool {
    let text = |pointer: &str| {
        profile
            .pointer(pointer)
            .and_then(|v| v.as_str())
            .unwrap_or("")
    };
    if ProviderType::from_lowercase(text("/protocol")) != Some(ProviderType::WebDav) {
        return false;
    }
    let username = text("/username");
    let filled =
        crate::connection_manifest::expand_username_in_path(text("/initialPath"), username)
            .unwrap_or_else(|_| text("/initialPath").to_string());
    is_legacy_jianguoyun_dav(
        &filled,
        text("/providerId"),
        text("/host"),
        profile_overlay_bound(profile),
    )
}

/// The start folder a saved profile connects to, from
/// [`profile_start_and_scope`]: `/` when the profile names none, an empty
/// one kept as it is. The MCP pool and the CLI agent connect read it here.
pub fn profile_start_folder(profile: &serde_json::Value) -> String {
    if profile
        .get("initialPath")
        .and_then(|v| v.as_str())
        .is_none()
    {
        return "/".to_string();
    }
    profile_start_and_scope(profile).start
}

/// Insert a single profile option into the `extra` map after normalizing the
/// key and serializing primitive JSON values to strings. Returns `true` when
/// an entry was written and `false` when skipped by the loader's rules.
pub fn insert_profile_option(
    extra: &mut HashMap<String, String>,
    key: &str,
    value: &serde_json::Value,
) -> bool {
    let normalized_key = canonicalize_profile_option_key(key);
    // Credential identity is the saved record's `id`, never an options
    // field a caller can choose (CWE-639). Skip here so every surface
    // that goes through this helper (CLI, MCP, agent, AI tools) agrees.
    if normalized_key == "profile_id" {
        return false;
    }
    // A launch link's secret handle belongs to that link's session: a
    // profile never carries one into a connection (launch_url::launch_secret).
    if normalized_key == "launch_secret" {
        return false;
    }
    // `ftpsMode` is only the fallback for profiles imported before the
    // importers wrote `tlsMode`: it never replaces a mode already set, so the
    // user's `tlsMode` wins whatever order the options are iterated in (the
    // callers walk a serde_json map, sorted today, insertion-ordered the day
    // a dependency enables `preserve_order`).
    if key == "ftpsMode" && extra.contains_key(&normalized_key) {
        return false;
    }
    // An empty TLS mode is no mode: it must not hide an imported `ftpsMode`
    // that came first, nor count as one set (CodeRabbit on #1524).
    if normalized_key == "tls_mode" && value.as_str().is_some_and(|v| v.trim().is_empty()) {
        return false;
    }
    // An empty branch is no branch: GUI `build_provider_config` skips it too.
    // Inserting `branch: ""` would shadow the host's `@branch` suffix and land
    // writes on the default branch instead.
    if normalized_key == "branch" && value.as_str().is_some_and(|v| v.trim().is_empty()) {
        return false;
    }

    if let Some(string_value) = value.as_str() {
        extra.insert(normalized_key, string_value.to_string());
        true
    } else if let Some(bool_value) = value.as_bool() {
        extra.insert(normalized_key, bool_value.to_string());
        true
    } else if let Some(number_value) = value.as_i64() {
        extra.insert(normalized_key, number_value.to_string());
        true
    } else if let Some(number_value) = value.as_u64() {
        extra.insert(normalized_key, number_value.to_string());
        true
    } else if let Some(number_value) = value.as_f64() {
        extra.insert(normalized_key, number_value.to_string());
        true
    } else {
        false
    }
}

/// Copy the entire `options` object from a saved profile into `extra`.
pub fn apply_profile_options(extra: &mut HashMap<String, String>, profile: &serde_json::Value) {
    if let Some(provider_id) = profile
        .get("providerId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra.insert(
            crate::providers::mega_df::PROVIDER_ID_META_KEY.to_string(),
            provider_id.to_string(),
        );
        // The preset id travels under two spellings: the meta key above, and the
        // plain `provider_id` that `to_provider_config` writes for the GUI path
        // and that providers read directly (swift.rs uses it to know a preset
        // whose object store has no TLS). Write both here, once, so a surface
        // that materialises a profile without going through a form (the MCP
        // pool, a scheduler, a benchmark) is not silently missing the plain one
        // and does not have to remember. The surfaces that break are always the
        // ones that carry a profile but no form.
        extra.insert("provider_id".to_string(), provider_id.to_string());
    }

    if let Some(opts) = profile.get("options").and_then(|v| v.as_object()) {
        for (k, v) in opts {
            let normalized = canonicalize_profile_option_key(k);
            // Credential identity is the saved record's `id`, never an
            // options field a caller can choose (CWE-639).
            if normalized == "profile_id" {
                continue;
            }
            // The inline S3 session token is resolved once, below, through the
            // same selector the backup export uses, so a conflicting camelCase
            // vs snake_case pair resolves identically on every surface instead
            // of depending on map iteration order.
            if normalized == "session_token" {
                continue;
            }
            insert_profile_option(extra, k, v);
        }
        if let Some(token) = inline_s3_session_token(profile.get("options")) {
            extra.insert("session_token".to_string(), token);
        }
    }
    // Every surface that loads a saved profile comes through here (CLI, MCP,
    // AeroCloud, cross-profile transfers, AI tools), so the GUI's FTP TLS
    // default is applied once, here (CodeRabbit on #1524).
    if let Some(protocol) = profile.get("protocol").and_then(|v| v.as_str()) {
        apply_saved_ftp_tls_default(extra, protocol);
    }

    // Issue #214: bind Jottacloud (and OAuth) per-profile vault keys.
    // ProviderFactory reads extra["profile_id"] to call with_profile_id;
    // without it the connect path looks at the legacy singleton and an
    // imported `jottacloud_refresh_<id>` blob is invisible. Stamped LAST
    // so options cannot override it.
    if let Some(id) = profile
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra.insert("profile_id".to_string(), id.to_string());
    }
}

/// Give a saved FTP or FTPS profile that names no TLS mode the one the GUI
/// connects it with: TLS required, explicit on FTP and implicit on FTPS, the
/// manifest default (owner decision 2026-11-06, #1506 Requested 198). Without
/// it the CLI, MCP, AeroCloud and the agent read such a profile as plaintext
/// and sent its password in the clear where the GUI refused to. A profile that
/// sets `tlsMode` (`none` included, plain FTP on purpose) or the imported
/// `ftpsMode` fallback keeps it: only a missing or empty mode is filled.
pub fn apply_saved_ftp_tls_default(extra: &mut HashMap<String, String>, protocol: &str) {
    let Some(spec) = crate::connection_manifest::connection_spec(protocol) else {
        return;
    };
    if !matches!(spec.token.as_str(), "ftp" | "ftps") {
        return;
    }
    if extra
        .get("tls_mode")
        .is_some_and(|mode| !mode.trim().is_empty())
    {
        return;
    }
    if let Some(mode) = spec.default_options.get("tlsMode").and_then(|v| v.as_str()) {
        extra.insert("tls_mode".to_string(), mode.to_string());
    }
}

/// The address a saved profile connects to: a non-blank `host`, else a
/// non-blank top-level `server` (some older or imported writers fill only
/// `server`). The one selector for both connection setup and profile
/// identity, so editing whichever field supplies the address changes what
/// approvals and transfer plans pin.
pub fn profile_server_address(profile: &serde_json::Value) -> &str {
    let host = profile.get("host").and_then(|v| v.as_str()).unwrap_or("");
    if !host.trim().is_empty() {
        return host;
    }
    profile
        .get("server")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("")
}

/// The initial options a saved profile starts from before its own `options`
/// are applied: protocol and preset defaults (with the same per-protocol and
/// relaxed-value exemptions as [`profile_connection_extra`]), protocol alias
/// options (such as `webdavs` seeding `tls_mode = "https"`), and `provider_id`.
/// One source of truth for the loader and for any reader that replays
/// `insert_profile_option` precedence over `profile.options`.
pub(crate) fn seeded_profile_options(
    profile: &serde_json::Value,
    provider_type: ProviderType,
) -> HashMap<String, String> {
    let mut extra = HashMap::new();
    if let Some(spec) = crate::connection_manifest::provider_spec(provider_type) {
        let raw_protocol = profile
            .get("protocol")
            .and_then(|v| v.as_str())
            .unwrap_or(&spec.token);
        let (_, provider_id) = crate::connection_manifest::canonical_protocol_and_provider(
            raw_protocol,
            profile.get("providerId").and_then(|v| v.as_str()),
        );
        let preset = provider_id
            .and_then(crate::connection_manifest::preset)
            .filter(|preset| preset.protocol == spec.token);
        for (key, value) in crate::connection_manifest::default_options(spec, preset) {
            // Missing mode identifies a legacy CLI profile. Creation already
            // materializes the native default in the saved options. The FTP
            // TLS mode is filled after the profile's own options instead
            // (`apply_saved_ftp_tls_default`), so an imported `ftpsMode`,
            // which never replaces a mode already set, still applies.
            if (provider_type == ProviderType::Proton && key == "proton_mode")
                || (matches!(provider_type, ProviderType::Ftp | ProviderType::Ftps)
                    && canonicalize_profile_option_key(&key) == "tls_mode")
            {
                continue;
            }
            if provider_type == ProviderType::S3
                && matches!(key.as_str(), "region" | "endpoint" | "pathStyle")
            {
                continue;
            }
            // A preset's relaxed default (Filen Desktop S3's verifyCert=false,
            // Blomp's cleartext storage) belongs to the preset's own address:
            // a profile that names the preset but points elsewhere does not
            // inherit it (CodeRabbit on #1524). An option the profile sets
            // itself still wins below.
            if crate::profile_security::is_relaxed_value(&key, &value)
                && !crate::profile_security::preset_owns_profile_address(profile)
            {
                continue;
            }
            insert_profile_option(&mut extra, &key, &value);
        }
        if let Some(alias) = crate::connection_manifest::connection_alias(raw_protocol) {
            for (key, value) in &alias.options {
                insert_profile_option(&mut extra, key, value);
            }
        }
        if let Some(id) = provider_id {
            extra.insert("provider_id".into(), id.into());
        }
    }
    extra
}

/// The provider options of a saved profile and the host to connect to, for a
/// surface that connects a profile without a form: the profile's own options
/// (bucket, region, endpoint, container, key path, profile id, ...) plus the
/// per-protocol defaults a profile leaves implicit. Azure stores its container
/// as `bucket`; an S3 preset may store only a bucket and its provider id, the
/// endpoint and region coming from the preset (and the host from the endpoint
/// when the profile has none); MEGA defaults to the native client.
///
/// The MCP pool and AeroCloud both build their connection here, so a profile
/// reaches the provider the same way through either.
pub fn profile_connection_extra(
    profile: &serde_json::Value,
    provider_type: ProviderType,
    host: &str,
) -> (HashMap<String, String>, String) {
    let mut extra = seeded_profile_options(profile, provider_type);
    apply_profile_options(&mut extra, profile);
    // A profile without a `protocol` field still gets the FTP TLS default of
    // the type it connects as.
    if let Some(spec) = crate::connection_manifest::provider_spec(provider_type) {
        apply_saved_ftp_tls_default(&mut extra, &spec.token);
    }

    if provider_type == ProviderType::Azure && !extra.contains_key("container") {
        if let Some(bucket) = extra.remove("bucket") {
            extra.insert("container".to_string(), bucket);
        }
    }

    let mut resolved_host = host.to_string();
    if provider_type == ProviderType::WebDav {
        let provider_id = profile.get("providerId").and_then(|v| v.as_str());
        if let Some(default_server) = apply_webdav_profile_defaults(provider_id, &resolved_host) {
            resolved_host = default_server;
        }
    }
    if provider_type == ProviderType::Swift && !host.contains("://") {
        if let Some(endpoint) = extra
            .get("endpoint")
            .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        {
            resolved_host = endpoint.clone();
        }
    }
    if provider_type == ProviderType::S3 {
        let provider_id = profile.get("providerId").and_then(|v| v.as_str());
        if let Some(endpoint) = apply_s3_profile_defaults(&mut extra, provider_id, host) {
            if resolved_host.trim().is_empty() {
                resolved_host = endpoint;
            }
        }
    }

    if provider_type == ProviderType::Mega && !extra.contains_key("mega_mode") {
        extra.insert("mega_mode".to_string(), "native".to_string());
    }

    if provider_type == ProviderType::Cloudinary {
        apply_cloudinary_profile_defaults(&mut extra, profile, &mut resolved_host);
    }

    (extra, resolved_host)
}

/// Cloudinary keeps the cloud name in the profile's `bucket` option, or in the
/// host when the user keyed it into the server entry; the API host is fixed.
pub fn apply_cloudinary_profile_defaults(
    extra: &mut HashMap<String, String>,
    profile: &serde_json::Value,
    host: &mut String,
) {
    let stored_cloud_name = profile
        .get("options")
        .and_then(|o| o.as_object())
        .and_then(|o| o.get("bucket"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(name) = stored_cloud_name {
        extra.insert("cloud_name".to_string(), name);
    } else if !host.trim().is_empty() && host != "api.cloudinary.com" {
        extra.insert("cloud_name".to_string(), host.trim().to_string());
    }
    if host.trim().is_empty() {
        *host = "api.cloudinary.com".to_string();
    }
}

/// The username and secret held by a saved profile's `server_{id}` credential.
/// The GUI stores either the bare password or a JSON object
/// (`{username, password}`, or an `access_token` / `api_key` in place of the
/// password); an object's empty or missing username falls back to the
/// profile's. Shared by the MCP pool and AeroCloud, which both connect a
/// profile without a form.
pub fn parse_server_credential(raw: &str, profile_username: &str) -> (String, String) {
    // A structured record is an object that carries a credential field: one
    // of the keys the writers of this entry use. Anything else is the bare
    // password itself, even when it parses as JSON: a password the user
    // typed as `{"notasecret":1}` or `12345` is stored raw by the form and
    // must reach the server exactly as entered, not dropped to an empty
    // password.
    let parsed = serde_json::from_str::<serde_json::Value>(raw).ok();
    // A JSON string is the stored form of some writers and is decoded, so an
    // escaped quote stays a quote.
    if let Some(serde_json::Value::String(secret)) = &parsed {
        return (profile_username.to_string(), secret.clone());
    }
    let structured = parsed
        .and_then(|value| value.as_object().cloned())
        .filter(|obj| {
            ["username", "password", "access_token", "api_key"]
                .iter()
                .any(|key| obj.get(*key).and_then(|v| v.as_str()).is_some())
        });
    match structured {
        Some(obj) => {
            let username = obj
                .get("username")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(profile_username)
                .to_string();
            let secret = obj
                .get("password")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("access_token").and_then(|v| v.as_str()))
                .or_else(|| obj.get("api_key").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            (username, secret)
        }
        None => (profile_username.to_string(), raw.to_string()),
    }
}

/// Which saved profile a connect asks the vault for (`use_saved_credential`):
/// the webview holds no password for it and sends none. A password the
/// caller typed and a launch handle both win, and a connect that does not
/// ask reads nothing: a profile that sends an empty password on purpose (key
/// auth, a token held in Rust) must not be handed a stored secret.
pub fn saved_credential_profile<'a>(
    password: &str,
    launch_secret: Option<&str>,
    requested: Option<bool>,
    profile_id: Option<&'a str>,
) -> Option<&'a str> {
    if requested != Some(true) || !password.is_empty() {
        return None;
    }
    if launch_secret.is_some_and(|handle| !handle.is_empty()) {
        return None;
    }
    profile_id.filter(|id| !id.is_empty())
}

/// The username and secret of a saved profile's `server_{id}` credential,
/// read through `read`. `Ok(None)` when the profile has none saved
/// (key auth, anonymous). A read that fails is an error: the caller declared
/// the password to be the saved one, so going on without it would only fail
/// later with a wrong reason.
///
/// A structured record is parsed like every other reader
/// ([`parse_server_credential`]). A JSON string is not. The form stores the
/// characters the user typed, and a writer that JSON-encodes a secret stores
/// the same bytes, so the two cannot be told apart. This is the form's
/// reconnect: the characters stay, quotes included. The other readers still
/// decode a JSON string.
pub fn saved_profile_credential<F>(
    profile_id: &str,
    profile_username: &str,
    read: F,
) -> Result<Option<(String, String)>, String>
where
    F: FnOnce(&str) -> Result<Option<String>, String>,
{
    let raw = read(&format!("server_{profile_id}"))?;
    Ok(raw
        .filter(|raw| !raw.is_empty())
        .map(|raw| parse_saved_form_credential(&raw, profile_username)))
}

/// The form's reconnect of one stored `server_{id}` value. A JSON string is
/// the typed password, quotes included. Anything else goes through
/// [`parse_server_credential`].
fn parse_saved_form_credential(raw: &str, profile_username: &str) -> (String, String) {
    let json_string = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .is_some_and(|value| value.is_string());
    if json_string {
        return (profile_username.to_string(), raw.to_string());
    }
    parse_server_credential(raw, profile_username)
}

/// The Filen API key of a saved profile (`filen_api_key_{id}`), for a connect
/// that asks for the profile's saved secrets (`use_saved_credential`): the
/// webview holds no key for it and sends none. `Ok(None)` when the connect
/// does not ask, names no profile, or the profile has no key saved. A read
/// that fails is an error, as for the password.
pub fn saved_filen_api_key<F>(
    requested: Option<bool>,
    profile_id: Option<&str>,
    read: F,
) -> Result<Option<String>, String>
where
    F: FnOnce(&str) -> Result<Option<String>, String>,
{
    let Some(profile_id) = profile_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    if requested != Some(true) {
        return Ok(None);
    }
    let key = read(&format!("filen_api_key_{profile_id}"))?;
    Ok(key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty()))
}

/// A stamp of the account a connect logged in with, for the page to tell two
/// logins of one saved profile apart without holding them: the same resolved
/// username, password and Filen API key give the same stamp for as long as
/// the app runs, any other account another one. The username is part of it
/// because a saved credential can override the profile's username: the same
/// password under another resolved username is another account. It is an
/// HMAC-SHA256 under a key drawn at first use and kept in this process only,
/// so the stamp does not carry the secrets and means nothing in another run.
pub fn account_stamp(
    username: Option<&str>,
    password: Option<&str>,
    filen_api_key: Option<&str>,
) -> String {
    use hmac::{Hmac, Mac};
    use rand::RngCore;
    static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(|| {
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        key
    });
    let mut mac =
        <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    // Each field goes in with its length, so a key is not a longer password.
    for field in [
        username.unwrap_or(""),
        password.unwrap_or(""),
        filen_api_key.unwrap_or(""),
    ] {
        mac.update(&(field.len() as u64).to_le_bytes());
        mac.update(field.as_bytes());
    }
    mac.finalize().into_bytes()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// An SSH credential and why it could not be read.
type SshCredential = (Option<(String, String)>, Option<String>);

/// [`saved_profile_credential`] for an SSH login, which can do without a
/// password: a key, or the server itself, may let the user in. So a read that
/// fails does not stop the login: its error is the second value, for
/// [`with_unread_password`] when the server refuses. Only a profile that
/// points to another server ([`PROFILE_MOVED`]) stops it.
pub fn saved_ssh_credential<F>(
    profile_id: &str,
    profile_username: &str,
    read: F,
) -> Result<SshCredential, String>
where
    F: FnOnce(&str) -> Result<Option<String>, String>,
{
    match saved_profile_credential(profile_id, profile_username, read) {
        Ok(credential) => Ok((credential, None)),
        Err(moved) if moved == PROFILE_MOVED => Err(moved),
        Err(unread) => Ok((None, Some(unread))),
    }
}

/// The refusal of a saved secret whose profile no longer names the server the
/// connection was made for. It names neither the new server nor the secret.
pub const PROFILE_MOVED: &str = "This saved profile now points to another server or no longer exists, so its saved password was not used. Connect again from My Servers.";

/// A field of a profile's target as text. Missing, null, empty and port 0 are
/// one value.
fn target_field(field: Option<&serde_json::Value>) -> String {
    match field {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(number)) if number.as_u64() != Some(0) => number.to_string(),
        _ => String::new(),
    }
}

/// Whether the saved profile `profile_id` still points where it did when the
/// connection was made. `sent` holds the profile's fields as the page read
/// them then (`savedProfileTarget` in the page), before it filled in a default
/// port or a preset's host: only fields of the same form are compared. Its
/// name, its folder and its password may change.
///
/// The provider is compared when both sides name one. An older profile may be
/// saved without, and My Servers sends the one its address stands for; or it
/// was saved with one after the connection was made. The other fields say the
/// server then, unless only the provider does ([`provider_names_the_server`]).
fn still_points_to(
    profiles: &[serde_json::Value],
    profile_id: &str,
    sent: Option<&serde_json::Value>,
) -> bool {
    let (Some(sent), Some(now)) = (
        sent.filter(|sent| sent.is_object()),
        profiles
            .iter()
            .find(|profile| profile.get("id").and_then(|id| id.as_str()) == Some(profile_id)),
    ) else {
        return false;
    };
    let endpoint = now
        .get("options")
        .and_then(|options| options.get("endpoint"));
    let same_address = target_field(sent.get("endpoint")) == target_field(endpoint)
        && ["protocol", "host", "port", "username"]
            .iter()
            .all(|key| target_field(sent.get(key)) == target_field(now.get(key)));
    let (then, today) = (
        target_field(sent.get("providerId")),
        target_field(now.get("providerId")),
    );
    same_address
        && match (then.is_empty(), today.is_empty()) {
            (true, false) => !provider_names_the_server(now, &today),
            (false, true) => !provider_names_the_server(now, &then),
            _ => then == today,
        }
}

/// Whether `profile` holds no address of its own, so that on `provider` it
/// connects to the server of that preset: no host, or for S3 no endpoint and
/// Amazon's host or none ([`apply_s3_profile_defaults`]). A provider that is
/// the protocol itself adds nothing to it.
fn provider_names_the_server(profile: &serde_json::Value, provider: &str) -> bool {
    let protocol = target_field(profile.get("protocol"));
    let host = target_field(profile.get("host"));
    let endpoint = target_field(profile.pointer("/options/endpoint"));
    if provider == protocol || !endpoint.trim().is_empty() {
        return false;
    }
    if protocol == "s3" {
        return crate::bridge_shared::map_s3_provider_from_endpoint(host.trim()) == "amazon-s3"
            && crate::connection_manifest::s3_preset_needs_endpoint(provider);
    }
    host.trim().is_empty()
        && crate::connection_manifest::preset(provider)
            .is_some_and(|preset| preset.defaults.contains_key("server"))
}

/// A saved secret read by `read`, given only while its profile still points to
/// the server the connection was made for ([`PROFILE_MOVED`] otherwise). The
/// profiles are read after the secret, so one saved for a new server before
/// this read is not given. With no secret there is nothing to check.
pub fn secret_for_target(
    profile_id: &str,
    sent: Option<&serde_json::Value>,
    read: impl FnOnce() -> Result<Option<String>, String>,
    profiles: impl FnOnce() -> Result<Vec<serde_json::Value>, String>,
) -> Result<Option<String>, String> {
    let secret = read()?.filter(|secret| !secret.is_empty());
    if secret.is_some() && !still_points_to(&profiles()?, profile_id, sent) {
        return Err(PROFILE_MOVED.to_string());
    }
    Ok(secret)
}

/// The saved profiles of the account a connect was captured for; `None` reads
/// the active account's.
pub fn saved_profiles_of(
    store: &crate::credential_store::CredentialStore,
    user_id: Option<i64>,
) -> Result<Vec<serde_json::Value>, String> {
    match user_id {
        Some(uid) => crate::user_partitions::cli_list_server_profiles_for_user(store, uid),
        None => crate::user_partitions::mcp_list_active_server_profiles(store),
    }
}

/// [`secret_for_target`] from the open vault.
pub fn saved_secret_for_target(
    user_id: Option<i64>,
    key: &str,
    profile_id: &str,
    sent: Option<&serde_json::Value>,
) -> Result<Option<String>, String> {
    secret_for_target(
        profile_id,
        sent,
        || saved_secret_from_vault(user_id, key),
        || saved_profiles_of(&open_vault()?, user_id),
    )
}

/// The refusal of an SSH login that went on without the saved password, which
/// may be the only reason: `unread` is why it could not be read.
pub fn with_unread_password(refusal: String, unread: Option<&str>) -> String {
    match unread {
        Some(unread) => {
            format!("{refusal}. The saved password was not used, it could not be read: {unread}")
        }
        None => refusal,
    }
}

/// [`resolve_saved_secret_owner_aware`] from the open vault; a locked one is an
/// error.
pub fn saved_secret_from_vault(user_id: Option<i64>, key: &str) -> Result<Option<String>, String> {
    resolve_saved_secret_owner_aware(&open_vault()?, user_id, key)
}

fn open_vault() -> Result<crate::credential_store::CredentialStore, String> {
    crate::credential_store::CredentialStore::from_cache().ok_or_else(|| {
        "The credential vault is locked, so this profile's saved password cannot be read"
            .to_string()
    })
}

/// A saved secret of the account a connect was captured for: `Some(uid)`
/// reads that account's partition (the shared vault only for the legacy
/// owner), `None` the active account's under the same rule, so two accounts
/// that share a profile id never read each other's.
pub fn resolve_saved_secret_owner_aware(
    store: &crate::credential_store::CredentialStore,
    user_id: Option<i64>,
    key: &str,
) -> Result<Option<String>, String> {
    let resolved = match user_id {
        Some(uid) => {
            crate::user_partitions::resolve_credential_for_user_owner_aware(store, uid, key)
        }
        None => crate::user_partitions::resolve_active_credential_owner_aware(store, key),
    }?;
    Ok(resolved.map(|secret| secret.to_string()))
}

/// Filen Desktop local bridges (filen-desktop-webdav / filen-desktop-s3)
/// authenticate to a loopback server whose credentials default to admin/admin
/// unless the user changed them in Filen Desktop > Network Drive. The GUI applies
/// this fallback at connect time (App.tsx normalizeProviderConnectionParams), but
/// the saved profile keeps the fields blank, so every non-GUI surface (CLI,
/// benchmark, MCP, schedulers) must apply the same fallback when materializing the
/// ProviderConfig. Without it the bridge rejects empty credentials with "Invalid
/// credentials" (WebDAV) / "signature does not match" (S3). Explicit values win.
///
/// The backend maps username/password to the right sink for both transports:
/// `WebDavConfig` reads them directly, `S3Config` maps them to
/// access_key_id/secret_access_key, so this one helper fixes both bridges.
pub fn apply_local_bridge_credential_defaults(
    provider_id: Option<&str>,
    username: &mut String,
    password: &mut String,
) {
    if matches!(
        provider_id,
        Some("filen-desktop-webdav") | Some("filen-desktop-s3")
    ) {
        if username.trim().is_empty() {
            *username = "admin".to_string();
        }
        if password.trim().is_empty() {
            *password = "admin".to_string();
        }
    }
}

/// Region a preset signs with when the profile stores none: its explicit
/// default or the first selectable region, shared with the frontend manifest.
fn s3_profile_default_region(provider_id: &str) -> Option<&'static str> {
    let preset = crate::connection_manifest::preset(provider_id)?;
    preset
        .defaults
        .get("region")
        .and_then(serde_json::Value::as_str)
        .or(preset.first_region.as_deref())
}

/// Addressing style declared by a preset. Unbranded custom endpoints retain
/// S3Config's own addressing heuristics.
fn s3_profile_default_path_style(provider_id: &str) -> Option<bool> {
    crate::connection_manifest::preset(provider_id)?
        .defaults
        .get("pathStyle")?
        .as_bool()
}

fn s3_profile_static_endpoint(provider_id: &str) -> Option<&'static str> {
    crate::connection_manifest::preset(provider_id)?
        .defaults
        .get("endpoint")?
        .as_str()
}

/// Region an explicit endpoint names, read back through the preset's
/// `{region}` template (`s3.us-south.cloud-object-storage.appdomain.cloud`
/// gives `us-south` for `ibm-cos`). `None` for a preset without such a
/// template, a template with other placeholders, or a host the template does
/// not produce (a virtual-hosted `bucket.` host, another provider). Mirrors
/// `regionFromS3Endpoint` in `src/providers/registry.ts`.
fn region_from_s3_template(template: &str, endpoint: &str) -> Option<String> {
    // A URI scheme is read in any case (`HTTPS://` as `https://`).
    fn without_scheme(value: &str) -> &str {
        ["https://", "http://"]
            .into_iter()
            .find(|scheme| {
                value
                    .get(..scheme.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
            })
            .map_or(value, |scheme| &value[scheme.len()..])
    }
    // The host alone, of the template as of the endpoint: a template that
    // names its port (`s3.{region}.coritan.com:7337`) kept the port in its
    // suffix while the endpoint's port was cut, so no endpoint ever matched.
    // The final dot of a fully qualified name is not part of it either, as in
    // the shared host table that picked the preset.
    fn host_of(value: &str) -> Option<&str> {
        without_scheme(value.trim())
            .split(['/', '?', '#'])
            .next()?
            .split(':')
            .next()
            .map(|host| host.trim_end_matches('.'))
    }
    let template = host_of(template)?;
    let (prefix, suffix) = template.split_once("{region}")?;
    if prefix.contains('{') || suffix.contains('{') {
        return None;
    }
    let host = host_of(endpoint)?.to_ascii_lowercase();
    let region = host.strip_prefix(prefix)?.strip_suffix(suffix)?;
    // Labels a vendor puts where the region goes that are not one (Greptile on
    // #1525): an internal endpoint (`oss-cn-hangzhou-internal.aliyuncs.com`)
    // names its region with a suffix, and an accelerate endpoint
    // (`oss-accelerate.aliyuncs.com`, `cos.accelerate.myqcloud.com`) names
    // none. Read as a region they would override a correct stored one.
    let region = region
        .strip_suffix(S3_INTERNAL_ENDPOINT_SUFFIX)
        .unwrap_or(region);
    (!region.is_empty()
        && !S3_NON_REGION_LABELS.contains(&region)
        && region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    .then(|| region.to_string())
}

/// Suffix of an S3 vendor's internal (same-cloud) endpoint label. Mirrored in
/// `regionFromS3Template` in src/providers/registry.ts.
const S3_INTERNAL_ENDPOINT_SUFFIX: &str = "-internal";

/// Endpoint labels in a region's place that name no region. Mirrored in
/// `regionFromS3Template` in src/providers/registry.ts.
const S3_NON_REGION_LABELS: [&str; 2] = ["accelerate", "accelerate-overseas"];

pub fn s3_region_from_endpoint(provider_id: &str, endpoint: &str) -> Option<String> {
    let template = s3_profile_endpoint_template(provider_id)?;
    region_from_s3_template(template, endpoint).or_else(|| {
        // A second domain of the service, which its preset does not offer.
        let other = match provider_id {
            "mega-s4" => MEGA_S4_LEGACY_ENDPOINT_TEMPLATE,
            "strg" => STRG_COM_ENDPOINT_TEMPLATE,
            _ => return None,
        };
        region_from_s3_template(other, endpoint)
    })
}

/// Endpoint host segment for a Cloudflare R2 jurisdiction code.
///
/// `eu` and `us` are the two jurisdictions R2 publishes; everything else,
/// including the empty string, is the default placement and contributes no
/// segment. Kept deliberately total (no `Option`): the caller substitutes into
/// a host template, where "unknown" and "not set" must both mean the default
/// endpoint rather than a failure to resolve. Mirrors `jurisdictionSegment` in
/// `src/providers/registry.ts`.
pub fn r2_jurisdiction_segment(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "eu" => ".eu",
        "us" => ".us",
        _ => "",
    }
}

/// Previous MEGA S4 region ids. They still expand to `s4.mega.io`.
/// The current preset does not offer them, and `megas4.com` rejects them.
const MEGA_S4_LEGACY_ENDPOINT_TEMPLATE: &str = "s3.{region}.s4.mega.io";

/// STRG serves the same regions on `strg.com` as on the preset's `strg.net`.
/// Mirrored in `src/providers/registry.ts`.
const STRG_COM_ENDPOINT_TEMPLATE: &str = "s3.{region}.strg.com";

fn mega_s4_legacy_region(region: &str) -> bool {
    matches!(
        region,
        "eu-central-1" | "eu-central-2" | "ca-central-1" | "ca-west-1"
    )
}

fn s3_profile_endpoint_template(provider_id: &str) -> Option<&'static str> {
    crate::connection_manifest::preset(provider_id)?
        .defaults
        .get("endpointTemplate")?
        .as_str()
}

/// Resolve the default server URL template from the connection manifest when a
/// named WebDAV preset profile leaves `host` omitted or blank.
pub fn apply_webdav_profile_defaults(provider_id: Option<&str>, host: &str) -> Option<String> {
    if !host.trim().is_empty() {
        return None;
    }
    let preset = crate::connection_manifest::preset(provider_id?)?;
    if preset.protocol != "webdav" || preset.generic {
        return None;
    }
    preset
        .defaults
        .get("server")?
        .as_str()
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .map(str::to_string)
}

/// Resolve S3 preset defaults (region, path_style, endpoint) from the provider
/// id. Values already present in `extra` take precedence. Returns the resolved
/// endpoint string so callers can use it as fallback host.
///
/// `host` is the profile's own host. Several importers (Cyberduck, restic)
/// and older profiles carry the endpoint there and nowhere else; when it names
/// a non-AWS endpoint it is the profile's explicit endpoint and wins over the
/// preset template, exactly like `extra["endpoint"]`. Without this the template
/// wrote `extra["endpoint"]`, which `S3Config` reads before the host, so a
/// Wasabi or IBM COS profile in one region was silently pointed at another.
pub fn apply_s3_profile_defaults(
    extra: &mut HashMap<String, String>,
    provider_id: Option<&str>,
    host: &str,
) -> Option<String> {
    let provider_id = provider_id?.trim();
    extra.insert(S3_PROVIDER_ID_META_KEY.to_string(), provider_id.to_string());

    // The explicit endpoint, if any: the stored option first, then a non-AWS
    // host (see below). A region it names is the one to sign with: SigV4
    // puts the region in the credential scope, and a regional endpoint
    // (IBM COS, Wasabi, ...) expects its own, not the preset default.
    let explicit_endpoint = extra
        .get("endpoint")
        .map(|endpoint| endpoint.trim().to_string())
        .filter(|endpoint| !endpoint.is_empty())
        .or_else(|| {
            let host = host.trim();
            (crate::bridge_shared::map_s3_provider_from_endpoint(host) != "amazon-s3")
                .then(|| host.to_string())
        });

    // The region the endpoint names wins over a stored one (#1506 Requested
    // 200): an importer (kopia, restic, mc, aws, rclone) stores its source's
    // region as given, often us-east-1, and a host that carries its region in
    // the preset's template signs with that region, spelled as the host
    // spells it (SigV4's credential scope is case-sensitive), as the same
    // profile made in the form does. The source says "profile" only when the
    // stored value is exactly that region. A stored region beside an
    // endpoint the template does not parse stays, trimmed.
    let named_region = explicit_endpoint
        .as_deref()
        .and_then(|endpoint| s3_region_from_endpoint(provider_id, endpoint));
    let stored_region = extra.get("region").map(|region| region.trim().to_string());
    let region_source = match (stored_region, named_region) {
        (stored, Some(named)) => {
            let source = if stored.as_deref() == Some(named.as_str()) {
                "profile"
            } else {
                // Versions up to 4.3.1 had no Akamai preset: they signed with
                // the stored region, and the sync history names it.
                if crate::connection_manifest::canonical_preset_id(provider_id)
                    == "linode-object-storage"
                {
                    extra.insert(
                        S3_TARGET_REGION_META_KEY.to_string(),
                        stored.unwrap_or_default(),
                    );
                }
                "endpoint"
            };
            extra.insert("region".to_string(), named);
            source
        }
        (Some(stored), None) => {
            extra.insert("region".to_string(), stored);
            "profile"
        }
        (None, None) => {
            if let Some(default_region) = s3_profile_default_region(provider_id) {
                extra.insert("region".to_string(), default_region.to_string());
            }
            "preset"
        }
    };
    extra.insert(
        S3_REGION_SOURCE_META_KEY.to_string(),
        region_source.to_string(),
    );

    let path_style_from_profile = extra.contains_key("path_style");
    if !path_style_from_profile {
        if let Some(path_style) = s3_profile_default_path_style(provider_id) {
            extra.insert("path_style".to_string(), path_style.to_string());
        }
    }
    extra.insert(
        S3_PATH_STYLE_SOURCE_META_KEY.to_string(),
        if path_style_from_profile {
            "profile"
        } else {
            "preset"
        }
        .to_string(),
    );

    let endpoint_from_profile = extra
        .get("endpoint")
        .map(|endpoint| endpoint.trim())
        .filter(|endpoint| !endpoint.is_empty())
        .is_some();

    if let Some(existing_endpoint) = extra
        .get("endpoint")
        .map(|endpoint| endpoint.trim())
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_string)
    {
        extra.insert(
            S3_ENDPOINT_SOURCE_META_KEY.to_string(),
            "profile".to_string(),
        );
        return Some(existing_endpoint);
    }

    let host = host.trim();
    if crate::bridge_shared::map_s3_provider_from_endpoint(host) != "amazon-s3" {
        extra.insert(
            S3_ENDPOINT_SOURCE_META_KEY.to_string(),
            "profile".to_string(),
        );
        return Some(host.to_string());
    }

    let resolved_endpoint = if let Some(endpoint) = s3_profile_static_endpoint(provider_id) {
        Some(endpoint.to_string())
    } else {
        let template = s3_profile_endpoint_template(provider_id)?;
        // A stored legacy MEGA region expands to the legacy host. The
        // current template would build a host MEGA does not publish.
        // An endpoint already stored on the profile is returned above
        // and is not rewritten.
        let template = if provider_id == "mega-s4"
            && extra
                .get("region")
                .is_some_and(|region| mega_s4_legacy_region(region))
        {
            MEGA_S4_LEGACY_ENDPOINT_TEMPLATE
        } else {
            template
        };
        let mut endpoint = template.to_string();

        if endpoint.contains("{region}") {
            let region = extra.get("region").map(String::as_str)?;
            endpoint = endpoint.replace("{region}", region);
        }

        // Jurisdiction: a bucket created in one answers ONLY on its own host
        // (`<account>.eu.r2.cloudflarestorage.com`). An absent or unknown value
        // is the default (no segment), never an error: every profile saved
        // before this option existed has no such key and must keep resolving to
        // the host it resolved to before.
        if endpoint.contains("{jurisdiction}") {
            let segment = r2_jurisdiction_segment(
                extra
                    .get("jurisdiction")
                    .map(String::as_str)
                    .unwrap_or_default(),
            );
            endpoint = endpoint.replace("{jurisdiction}", segment);
        }

        if endpoint.contains("{accountId}") {
            let account_id = extra
                .get("accountId")
                .or_else(|| extra.get("account_id"))
                .map(String::as_str)?;
            endpoint = endpoint.replace("{accountId}", account_id);
        }

        if endpoint.contains('{') {
            None
        } else {
            Some(endpoint)
        }
    }?;

    extra.insert("endpoint".to_string(), resolved_endpoint.clone());
    extra.insert(
        S3_ENDPOINT_SOURCE_META_KEY.to_string(),
        if endpoint_from_profile {
            "profile"
        } else {
            "preset"
        }
        .to_string(),
    );
    Some(resolved_endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A saved secret goes only where its profile points: every field of the
    /// target refuses it, and so do a deleted profile and a caller that does
    /// not say where it connects. The name, the folder, other options and the
    /// password itself may change.
    #[test]
    fn a_saved_secret_is_given_only_for_the_target_its_profile_has_now() {
        let sent = serde_json::json!({
            "protocol": "s3", "providerId": null, "host": "a.example", "port": 0,
            "username": "u", "endpoint": "https://a.example",
        });
        let saved = serde_json::json!({
            "id": "srv_1", "name": "Nas", "protocol": "s3", "host": "a.example",
            "username": "u", "options": { "endpoint": "https://a.example" },
        });
        let give = |sent: Option<&serde_json::Value>, profiles: Vec<serde_json::Value>| {
            let secret = || Ok(Some("pw".to_string()));
            secret_for_target("srv_1", sent, secret, || Ok(profiles))
        };
        let given = Ok(Some("pw".to_string()));
        let moved = Err(PROFILE_MOVED.to_string());
        assert_eq!(give(Some(&sent), vec![saved.clone()]), given);

        let mut renamed = saved.clone();
        renamed["name"] = "Other".into();
        renamed["initialPath"] = "/photos".into();
        renamed["port"] = 0.into();
        renamed["providerId"] = "".into();
        renamed["options"]["bucket"] = "b".into();
        assert_eq!(give(Some(&sent), vec![renamed]), given);

        for (key, value) in [
            ("protocol", serde_json::json!("webdav")),
            ("host", serde_json::json!("b.example")),
            ("port", serde_json::json!(8443)),
            ("username", serde_json::json!("other")),
            (
                "options",
                serde_json::json!({ "endpoint": "https://b.example" }),
            ),
            ("options", serde_json::json!({})),
            ("id", serde_json::json!("srv_2")),
        ] {
            let mut edited = saved.clone();
            edited[key] = value;
            assert_eq!(give(Some(&sent), vec![edited]), moved, "{key}");
        }
        assert_eq!(give(Some(&sent), vec![]), moved, "deleted");
        assert_eq!(give(None, vec![saved.clone()]), moved, "no target sent");
        let null = serde_json::Value::Null;
        assert_eq!(give(Some(&null), vec![saved.clone()]), moved);

        for empty in [None, Some(String::new())] {
            let none = secret_for_target("srv_1", None, || Ok(empty), || panic!("not read"));
            assert_eq!(none, Ok(None), "no secret, nothing to check");
        }
        let locked = || Err("the list is locked".to_string());
        let unread = secret_for_target("srv_1", Some(&sent), || Ok(Some("pw".into())), locked);
        assert_eq!(unread, Err("the list is locked".to_string()));
        assert!(!PROFILE_MOVED.contains("example"));
    }

    /// A profile saved without a provider, and the one My Servers finds for its
    /// address: the same server, whichever side names it. Two providers are
    /// two servers, and so is a missing one where nothing else names a server.
    #[test]
    fn a_missing_provider_moves_a_profile_only_where_nothing_else_names_the_server() {
        let give = |address: &serde_json::Value, then: Option<&str>, today: Option<&str>| {
            let mut sent = address.clone();
            sent["providerId"] = then.into();
            let mut saved = serde_json::json!({
                "id": "srv_1", "protocol": address["protocol"], "host": address["host"],
                "port": 443, "username": "u",
                "options": { "endpoint": address["endpoint"] },
            });
            // Missing in an older profile, not null.
            if let Some(provider) = today {
                saved["providerId"] = provider.into();
            }
            let secret = || Ok(Some("pw".to_string()));
            secret_for_target("srv_1", Some(&sent), secret, || Ok(vec![saved]))
        };
        let address = |protocol: &str, host: &str, endpoint: &str| {
            serde_json::json!({
                "protocol": protocol, "host": host, "port": 443, "username": "u",
                "endpoint": endpoint,
            })
        };
        let given = Ok(Some("pw".to_string()));
        let moved = Err(PROFILE_MOVED.to_string());

        for (place, provider) in [
            (address("s3", "s3.eu-central-1.wasabisys.com", ""), "wasabi"),
            (address("s3", "", "https://s3.wasabisys.com"), "wasabi"),
            (address("s3", "s3.amazonaws.com", ""), "amazon-s3"),
            (address("s3", "", ""), "amazon-s3"),
            (
                address("webdav", "https://app.koofr.net/dav/Koofr", ""),
                "koofr",
            ),
            (address("sftp", "sftp.dosya.dev", ""), "dosya-sftp"),
            (address("filen", "", ""), "filen"),
            (address("cloudinary", "", ""), "cloudinary"),
        ] {
            for (then, today) in [(Some(provider), None), (None, Some(provider))] {
                let result = give(&place, then, today);
                assert_eq!(result, given, "{place}: {then:?}, {today:?}");
            }
            let other = give(&place, Some(provider), Some("another"));
            assert_eq!(other, moved, "{place}: two providers");
        }
        for (place, provider) in [
            (address("s3", "", ""), "wasabi"),
            (address("s3", "s3.amazonaws.com", ""), "wasabi"),
            (address("webdav", "", ""), "koofr"),
            (address("swift", "", ""), "blomp"),
        ] {
            for (then, today) in [(Some(provider), None), (None, Some(provider))] {
                let result = give(&place, then, today);
                assert_eq!(result, moved, "{place}: {then:?}, {today:?}");
            }
            assert_eq!(give(&place, Some(provider), Some(provider)), given);
        }
    }

    /// The vault is asked for a saved password only when the connect asks
    /// for it and holds nothing itself.
    #[test]
    fn a_saved_credential_is_read_only_when_the_connect_asks_and_holds_none() {
        assert_eq!(
            saved_credential_profile("", None, Some(true), Some("srv_1")),
            Some("srv_1")
        );
        assert_eq!(
            saved_credential_profile("", Some(""), Some(true), Some("srv_1")),
            Some("srv_1")
        );
        // A typed password wins.
        assert_eq!(
            saved_credential_profile("typed", None, Some(true), Some("srv_1")),
            None
        );
        // A launch handle wins.
        assert_eq!(
            saved_credential_profile("", Some("handle"), Some(true), Some("srv_1")),
            None
        );
        // Not asked: an empty password sent on purpose stays empty.
        assert_eq!(
            saved_credential_profile("", None, None, Some("srv_1")),
            None
        );
        assert_eq!(
            saved_credential_profile("", None, Some(false), Some("srv_1")),
            None
        );
        // No saved profile to read for.
        assert_eq!(saved_credential_profile("", None, Some(true), None), None);
        assert_eq!(
            saved_credential_profile("", None, Some(true), Some("")),
            None
        );
    }

    /// The saved credential is read under the profile's own key. A structured
    /// record is parsed as the other readers parse it. A failed read is an error.
    #[test]
    fn a_saved_credential_is_parsed_like_every_reader_and_fails_closed() {
        let mut asked = Vec::new();
        let plain = saved_profile_credential("srv_1", "alice", |key| {
            asked.push(key.to_string());
            Ok(Some("s3cret".to_string()))
        })
        .unwrap();
        assert_eq!(asked, vec!["server_srv_1".to_string()]);
        assert_eq!(plain, Some(("alice".to_string(), "s3cret".to_string())));

        let object = saved_profile_credential("srv_1", "alice", |_| {
            Ok(Some(r#"{"username":"bob","password":"pw"}"#.to_string()))
        })
        .unwrap();
        assert_eq!(object, Some(("bob".to_string(), "pw".to_string())));

        assert_eq!(
            saved_profile_credential("srv_1", "alice", |_| Ok(None)).unwrap(),
            None
        );
        assert_eq!(
            saved_profile_credential("srv_1", "alice", |_| Ok(Some(String::new()))).unwrap(),
            None
        );
        let err =
            saved_profile_credential("srv_1", "alice", |_| Err("partition locked".to_string()))
                .unwrap_err();
        assert!(err.contains("partition locked"), "{err}");
    }

    /// The Filen key of a saved profile is read only for a connect that asks
    /// for the profile's saved secrets, and a read that fails is an error.
    #[test]
    fn the_saved_filen_key_is_read_only_for_a_connect_that_asks() {
        let read = |key: &str| {
            assert_eq!(key, "filen_api_key_srv_1");
            Ok(Some("  key-1\n".to_string()))
        };
        assert_eq!(
            saved_filen_api_key(Some(true), Some("srv_1"), read)
                .unwrap()
                .as_deref(),
            Some("key-1")
        );
        let never = |key: &str| -> Result<Option<String>, String> { panic!("read {key}") };
        assert_eq!(
            saved_filen_api_key(None, Some("srv_1"), never).unwrap(),
            None
        );
        assert_eq!(
            saved_filen_api_key(Some(false), Some("srv_1"), never).unwrap(),
            None
        );
        assert_eq!(saved_filen_api_key(Some(true), None, never).unwrap(), None);
        assert_eq!(
            saved_filen_api_key(Some(true), Some(""), never).unwrap(),
            None
        );
        assert_eq!(
            saved_filen_api_key(Some(true), Some("srv_1"), |_| Ok(Some("  ".to_string()))).unwrap(),
            None
        );
        let err = saved_filen_api_key(Some(true), Some("srv_1"), |_| {
            Err("partition locked".to_string())
        })
        .unwrap_err();
        assert!(err.contains("partition locked"), "{err}");
    }

    /// The account stamp is the same for the same account and another for
    /// any other, and it does not carry the secrets. The resolved username
    /// is part of the account: a saved credential that overrides it changes
    /// the stamp even when the password is unchanged.
    #[test]
    fn an_account_stamp_follows_the_account_without_carrying_its_secrets() {
        let stamp = account_stamp(Some("alice"), Some("hunter2-secret"), None);
        assert_eq!(
            stamp,
            account_stamp(Some("alice"), Some("hunter2-secret"), None)
        );
        assert_eq!(stamp.len(), 32);
        assert!(!stamp.contains("hunter2"), "{stamp}");
        assert!(!stamp.contains("alice"), "{stamp}");
        assert_ne!(
            stamp,
            account_stamp(Some("alice"), Some("hunter3-secret"), None)
        );
        assert_ne!(
            stamp,
            account_stamp(Some("alice"), Some("hunter2-secret"), Some("key"))
        );
        // Another resolved username under the same password is another account.
        assert_ne!(
            stamp,
            account_stamp(Some("bob"), Some("hunter2-secret"), None)
        );
        // The fields are told apart: a key is not a longer password, and a
        // username is not the start of one.
        assert_ne!(
            account_stamp(Some("alice"), Some("ab"), Some("c")),
            account_stamp(Some("alice"), Some("a"), Some("bc"))
        );
        assert_ne!(
            account_stamp(Some("ab"), Some("c"), None),
            account_stamp(Some("a"), Some("bc"), None)
        );
        assert_eq!(
            account_stamp(None, None, None),
            account_stamp(Some(""), Some(""), Some(""))
        );
    }

    /// A password the form stored raw reaches a saved reconnect unchanged,
    /// even when the raw text parses as JSON: a number stays its digits, an
    /// object with no credential field is not a structured record, and a
    /// password typed with its quotes stays quoted. The other readers still
    /// decode that quoted text, which is how a JSON-encoding writer is read.
    #[test]
    fn a_raw_password_that_parses_as_json_is_the_password_itself() {
        for raw in ["12345", r#"{"notasecret":1}"#, r#""secret""#, r#""a\"b""#] {
            let saved = saved_profile_credential("srv_1", "alice", |key| {
                assert_eq!(key, "server_srv_1");
                Ok(Some(raw.to_string()))
            })
            .unwrap();
            assert_eq!(
                saved,
                Some(("alice".to_string(), raw.to_string())),
                "the stored raw password {raw} must reconnect unchanged"
            );
        }
        assert_eq!(
            parse_server_credential(r#""secret""#, "alice"),
            ("alice".to_string(), "secret".to_string()),
            "a JSON-encoding reader still decodes a quoted string"
        );
        assert_eq!(
            parse_server_credential(r#""a\"b""#, "alice"),
            ("alice".to_string(), "a\"b".to_string()),
            "a JSON-encoding reader still decodes an escaped quote"
        );
    }
    use serde_json::json;

    #[test]
    fn strip_legacy_nextcloud_webdav_root_strips_exact_wk_path() {
        assert_eq!(
            strip_legacy_nextcloud_webdav_root(
                "/remote.php/dav/files/aeroftpdev",
                "tabdigital",
                "aeroftpdev"
            ),
            "/"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root(
                "/remote.php/dav/files/aeroftpdev/",
                "tabdigital-webdav",
                "aeroftpdev"
            ),
            "/"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice", "felicloud", "alice"),
            "/"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice/", "murena", "alice"),
            "/"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice", "nextcloud", "alice"),
            "/"
        );
    }

    #[test]
    fn strip_legacy_nextcloud_webdav_root_keeps_subfolders() {
        assert_eq!(
            strip_legacy_nextcloud_webdav_root(
                "/remote.php/dav/files/alice/Documents",
                "tabdigital",
                "alice"
            ),
            "/remote.php/dav/files/alice/Documents"
        );
    }

    #[test]
    fn strip_legacy_nextcloud_webdav_root_skips_other_providers() {
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice", "webdav", "alice"),
            "/remote.php/dav/files/alice"
        );
    }

    #[test]
    fn strip_legacy_nextcloud_webdav_root_requires_username() {
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice", "tabdigital", ""),
            "/remote.php/dav/files/alice"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice", "murena", "   "),
            "/remote.php/dav/files/alice"
        );
    }

    #[test]
    fn strip_legacy_nextcloud_webdav_root_compares_the_stored_username() {
        // A padded username is not trimmed into another account's root.
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice/", "murena", " alice "),
            "/remote.php/dav/files/alice/"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root(
                "/remote.php/dav/files/ alice /",
                "murena",
                " alice "
            ),
            "/"
        );
        assert_eq!(
            strip_legacy_nextcloud_webdav_root("/remote.php/dav/files/alice/", "murena", "alice"),
            "/"
        );
    }

    /// The start folder and the overlay folder of every case of the shared
    /// table, which the GUI twin (`startAndScope`, `profileStartAndScope`)
    /// runs too: one rule for both folders, on both sides.
    #[test]
    fn the_start_and_the_scope_follow_the_shared_table() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../src/shared/start-and-scope-cases.json"))
                .unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() >= 20, "{}", cases.len());
        let mut runs = 0;
        for case in cases {
            let name = case["case"].as_str().unwrap();
            let user = case["user"].as_str().unwrap();
            let initial = case.get("initialPath").and_then(|v| v.as_str());
            let scope = case.get("remoteScope").and_then(|v| v.as_str());
            let host = case.get("host").and_then(|v| v.as_str()).unwrap_or("");
            // A binding that names a folder is enabled, as the profile form
            // saves it; `bound` binds one with no folder of its own. The
            // server's answer that a real `dav` folder exists keeps the
            // written folder the same way (`davFolder`).
            let bound =
                scope.is_some() || case.get("bound").and_then(|v| v.as_bool()).unwrap_or(false);
            let dav_folder = case.get("davFolder").and_then(|v| v.as_str());
            let keep_written = bound || dav_folder == Some("present");
            let expected = StartAndScope {
                start: case["start"].as_str().unwrap().to_string(),
                scope: case["scope"].as_str().unwrap().to_string(),
            };
            for id in case["providerIds"].as_array().unwrap() {
                let id = id.as_str().unwrap();
                if case.get("template").is_none() {
                    assert_eq!(
                        start_and_scope(
                            initial.unwrap_or(""),
                            scope.unwrap_or(""),
                            id,
                            user,
                            host,
                            keep_written
                        ),
                        expected,
                        "{name} ({id})"
                    );
                }
                let mut profile = json!({ "providerId": id, "username": user, "host": host });
                if let Some(initial) = initial {
                    profile["initialPath"] = json!(initial);
                }
                if let Some(scope) = scope {
                    profile["aeroCryptOverlay"] = json!({ "enabled": true, "remoteScope": scope });
                } else if bound {
                    profile["aeroCryptOverlay"] = json!({ "enabled": true });
                }
                if let Some(dav_folder) = dav_folder {
                    profile["jianguoyunDavFolder"] = json!(dav_folder);
                }
                assert_eq!(
                    profile_start_and_scope(&profile),
                    expected,
                    "{name} ({id}, profile)"
                );
                runs += 1;
            }
        }
        assert!(runs >= 30, "{runs}");
    }

    /// The saved answer that the account has a real top-level `dav` folder
    /// keeps the written start folder; a missing or "absent" answer reads
    /// the old-preset root, exactly as an unprobed profile does.
    #[test]
    fn the_dav_folder_answer_keeps_or_strips_the_written_start() {
        let profile = |field: Option<&str>| {
            let mut profile = json!({
                "id": "srv_dav",
                "providerId": "jianguoyun",
                "host": "https://dav.jianguoyun.com/dav",
                "username": "a@b.c",
                "initialPath": "/dav/",
            });
            if let Some(field) = field {
                profile["jianguoyunDavFolder"] = json!(field);
            }
            profile
        };
        assert_eq!(profile_start_folder(&profile(None)), "/");
        assert_eq!(profile_start_folder(&profile(Some("absent"))), "/");
        assert_eq!(profile_start_folder(&profile(Some("present"))), "/dav/");
        assert_eq!(
            profile_start_and_scope(&profile(Some("present"))),
            StartAndScope {
                start: "/dav/".to_string(),
                scope: "/dav/".to_string(),
            }
        );
    }

    /// A user name that cannot fill the template leaves both folders as
    /// written: no legacy root is read out of a placeholder.
    #[test]
    fn an_unfilled_template_is_no_legacy_root() {
        for user in ["", "   ", "a/b", ".."] {
            let profile = json!({
                "providerId": "murena",
                "username": user,
                "initialPath": "/remote.php/dav/files/{username}/",
            });
            assert_eq!(
                profile_start_and_scope(&profile),
                StartAndScope {
                    start: "/remote.php/dav/files/{username}/".to_string(),
                    scope: "/remote.php/dav/files/{username}/".to_string(),
                },
                "{user:?}"
            );
        }
    }

    /// The hosted-Nextcloud preset list the root strip applies to is the
    /// GUI's, item for item, so a preset added on one side only cannot make
    /// the GUI and the CLI/MCP open different folders.
    #[test]
    fn the_nextcloud_root_presets_match_the_gui() {
        let ts = include_str!("../../src/utils/legacyStartFolder.ts");
        let start = ts
            .find("NEXTCLOUD_ROOT_PRESETS: ReadonlySet<string> = new Set([")
            .expect("set in legacyStartFolder.ts");
        let set = &ts[start..start + ts[start..].find("]);").expect("end of the GUI set")];
        let gui_ids: Vec<&str> = set.split('\'').skip(1).step_by(2).collect();
        assert_eq!(gui_ids, NEXTCLOUD_ROOT_PRESETS);
    }

    #[test]
    fn normalize_known_camel_case_keys() {
        assert_eq!(normalize_profile_option_key("tlsMode"), "tls_mode");
        assert_eq!(
            normalize_profile_option_key("trustPasvAddress"),
            "trust_pasv_address"
        );
        assert_eq!(
            normalize_profile_option_key("allowCleartextStorage"),
            "allow_cleartext_storage_endpoint"
        );
        assert_eq!(normalize_profile_option_key("webdavScheme"), "tls_mode");
        assert_eq!(normalize_profile_option_key("verifyCert"), "verify_cert");
        assert_eq!(normalize_profile_option_key("pathStyle"), "path_style");
        assert_eq!(normalize_profile_option_key("accountName"), "account_name");
        assert_eq!(normalize_profile_option_key("accessKey"), "access_key");
        assert_eq!(normalize_profile_option_key("sasToken"), "sas_token");
        assert_eq!(normalize_profile_option_key("pcloudRegion"), "region");
        assert_eq!(normalize_profile_option_key("githubBranch"), "branch");
    }

    #[test]
    fn normalize_passes_through_unknown_keys() {
        assert_eq!(normalize_profile_option_key("region"), "region");
        assert_eq!(normalize_profile_option_key("endpoint"), "endpoint");
        assert_eq!(normalize_profile_option_key("bucket"), "bucket");
        assert_eq!(
            normalize_profile_option_key("private_key_path"),
            "private_key_path"
        );
        // Mechanical conversion is canonicalize's job, not the alias table's.
        assert_eq!(
            normalize_profile_option_key("privateKeyPath"),
            "privateKeyPath"
        );
    }

    #[test]
    fn canonicalize_aliases_then_mechanical_camel_case() {
        assert_eq!(canonicalize_profile_option_key("webdavScheme"), "tls_mode");
        assert_eq!(
            canonicalize_profile_option_key("allowCleartextStorage"),
            "allow_cleartext_storage_endpoint"
        );
        assert_eq!(canonicalize_profile_option_key("pcloudRegion"), "region");
        assert_eq!(canonicalize_profile_option_key("githubBranch"), "branch");
        assert_eq!(
            canonicalize_profile_option_key("sessionToken"),
            "session_token"
        );
        assert_eq!(canonicalize_profile_option_key("roleArn"), "role_arn");
        assert_eq!(
            canonicalize_profile_option_key("privateKeyPath"),
            "private_key_path"
        );
        assert_eq!(
            canonicalize_profile_option_key("trustUnknownHosts"),
            "trust_unknown_hosts"
        );
        assert_eq!(
            canonicalize_profile_option_key("sseKmsKeyId"),
            "sse_kms_key_id"
        );
        assert_eq!(canonicalize_profile_option_key("bucket"), "bucket");
        assert_eq!(
            canonicalize_profile_option_key("private_key_path"),
            "private_key_path"
        );
        assert_eq!(canonicalize_profile_option_key("drive_id"), "drive_id");
        // A mechanical rewrite of the alias would be the wrong provider key.
        assert_ne!(
            canonicalize_profile_option_key("webdavScheme"),
            "webdav_scheme"
        );
        assert_ne!(
            canonicalize_profile_option_key("allowCleartextStorage"),
            "allow_cleartext_storage"
        );
        assert_ne!(
            canonicalize_profile_option_key("pcloudRegion"),
            "pcloud_region"
        );
    }

    #[test]
    fn insert_profile_option_maps_non_alias_camel_case() {
        let mut extra = HashMap::new();
        insert_profile_option(&mut extra, "privateKeyPath", &json!("/tmp/id"));
        insert_profile_option(&mut extra, "webdavScheme", &json!("https"));
        insert_profile_option(&mut extra, "allowCleartextStorage", &json!(true));
        assert_eq!(
            extra.get("private_key_path").map(String::as_str),
            Some("/tmp/id")
        );
        assert_eq!(extra.get("tls_mode").map(String::as_str), Some("https"));
        assert_eq!(
            extra
                .get("allow_cleartext_storage_endpoint")
                .map(String::as_str),
            Some("true")
        );
        assert!(!extra.contains_key("webdavScheme"));
        assert!(!extra.contains_key("webdav_scheme"));
        assert!(!extra.contains_key("allowCleartextStorage"));
        assert!(!extra.contains_key("allow_cleartext_storage"));
    }

    #[test]
    fn ibm_cos_preset_resolves_region_path_style_and_endpoint() {
        // IBM Cloud Object Storage (free tier): regional public endpoint
        // `s3.{region}.cloud-object-storage.appdomain.cloud`, virtual-hosted
        // addressing, EU default. Explicit profile values must win over the
        // preset (same precedence contract as the wasabi preset).
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("ibm-cos"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://s3.eu-de.cloud-object-storage.appdomain.cloud")
        );
        assert_eq!(extra.get("region").map(String::as_str), Some("eu-de"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("false"));

        let mut explicit = HashMap::new();
        explicit.insert("region".to_string(), "us-south".to_string());
        explicit.insert("path_style".to_string(), "true".to_string());
        let endpoint = apply_s3_profile_defaults(&mut explicit, Some("ibm-cos"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://s3.us-south.cloud-object-storage.appdomain.cloud")
        );
        assert_eq!(explicit.get("path_style").map(String::as_str), Some("true"));
    }

    #[test]
    fn fastly_preset_resolves_region_path_style_and_endpoint() {
        // Fastly Object Storage: the endpoint is `https://{region}.object.fastlystorage.app`,
        // path-style only, Frankfurt by default. Explicit profile values win
        // over the preset, and `us-east` stays a different host from `us-east-1`.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("fastly"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://eu-central-1.object.fastlystorage.app")
        );
        assert_eq!(
            extra.get("region").map(String::as_str),
            Some("eu-central-1")
        );
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));

        let mut explicit = HashMap::new();
        explicit.insert("region".to_string(), "us-east".to_string());
        explicit.insert("path_style".to_string(), "false".to_string());
        let endpoint = apply_s3_profile_defaults(&mut explicit, Some("fastly"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://us-east.object.fastlystorage.app")
        );
        assert_eq!(
            explicit.get("path_style").map(String::as_str),
            Some("false")
        );

        // The alias used by imports resolves to the same preset.
        let mut aliased = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut aliased, Some("fastly-object-storage"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://eu-central-1.object.fastlystorage.app")
        );
    }

    #[test]
    fn coritan_preset_resolves_region_path_style_and_endpoint_with_port() {
        // Coritan: `https://s3.{region}.coritan.com:7337`, path-style,
        // Frankfurt by default. The port is part of the template, and an
        // endpoint with that port still gives its region back.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("coritan"), "");
        assert_eq!(endpoint.as_deref(), Some("https://s3.fra.coritan.com:7337"));
        assert_eq!(extra.get("region").map(String::as_str), Some("fra"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));

        let mut explicit = HashMap::new();
        explicit.insert("region".to_string(), "sin".to_string());
        let endpoint = apply_s3_profile_defaults(&mut explicit, Some("coritan"), "");
        assert_eq!(endpoint.as_deref(), Some("https://s3.sin.coritan.com:7337"));

        // A profile that stores only the endpoint signs for its region.
        let mut imported = HashMap::new();
        apply_s3_profile_defaults(
            &mut imported,
            Some("coritan"),
            "https://s3.lhr.coritan.com:7337",
        );
        assert_eq!(imported.get("region").map(String::as_str), Some("lhr"));
        assert_eq!(
            imported.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
    }

    #[test]
    fn strg_preset_resolves_region_path_style_and_endpoint() {
        // STRG: `https://s3.{region}.strg.net`, path-style, eu-central-1 by
        // default. A profile that stores only the endpoint signs for the
        // region its host names.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("strg"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://s3.eu-central-1.strg.net")
        );
        assert_eq!(
            extra.get("region").map(String::as_str),
            Some("eu-central-1")
        );
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));

        let mut explicit = HashMap::new();
        explicit.insert("region".to_string(), "us-east-1".to_string());
        let endpoint = apply_s3_profile_defaults(&mut explicit, Some("strg"), "");
        assert_eq!(endpoint.as_deref(), Some("https://s3.us-east-1.strg.net"));

        let mut imported = HashMap::new();
        apply_s3_profile_defaults(&mut imported, Some("strg"), "https://s3.us-east-1.strg.net");
        assert_eq!(
            imported.get("region").map(String::as_str),
            Some("us-east-1")
        );
        assert_eq!(
            imported.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
    }

    #[test]
    fn telnyx_preset_resolves_region_path_style_and_endpoint() {
        // Telnyx: `https://{region}.telnyxcloudstorage.com`, path-style,
        // us-central-1 by default.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("telnyx"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://us-central-1.telnyxcloudstorage.com")
        );
        assert_eq!(
            extra.get("region").map(String::as_str),
            Some("us-central-1")
        );
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));

        let mut explicit = HashMap::new();
        explicit.insert("region".to_string(), "eu-central-1".to_string());
        let endpoint = apply_s3_profile_defaults(&mut explicit, Some("telnyx"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://eu-central-1.telnyxcloudstorage.com")
        );

        let mut imported = HashMap::new();
        apply_s3_profile_defaults(
            &mut imported,
            Some("telnyx"),
            "https://ap-southeast-1.telnyxcloudstorage.com",
        );
        assert_eq!(
            imported.get("region").map(String::as_str),
            Some("ap-southeast-1")
        );
        assert_eq!(
            imported.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
    }

    #[test]
    fn scaleway_preset_resolves_region_path_style_and_endpoint() {
        // Scaleway: `https://s3.{region}.scw.cloud`, path-style, fr-par by
        // default.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("scaleway"), "");
        assert_eq!(endpoint.as_deref(), Some("https://s3.fr-par.scw.cloud"));
        assert_eq!(extra.get("region").map(String::as_str), Some("fr-par"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));

        let mut explicit = HashMap::new();
        explicit.insert("region".to_string(), "nl-ams".to_string());
        let endpoint = apply_s3_profile_defaults(&mut explicit, Some("scaleway"), "");
        assert_eq!(endpoint.as_deref(), Some("https://s3.nl-ams.scw.cloud"));

        let mut imported = HashMap::new();
        apply_s3_profile_defaults(
            &mut imported,
            Some("scaleway"),
            "https://s3.pl-waw.scw.cloud",
        );
        assert_eq!(imported.get("region").map(String::as_str), Some("pl-waw"));
        assert_eq!(
            imported.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
    }

    #[test]
    fn akamai_preset_resolves_region_path_style_and_endpoint() {
        // Akamai Cloud (Linode): `https://{region}.linodeobjects.com`, where
        // the label is the S3 endpoint id, not the Akamai region id.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("linode-object-storage"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://us-iad-18.linodeobjects.com")
        );
        assert_eq!(extra.get("region").map(String::as_str), Some("us-iad-18"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));

        // Every alias answers as the preset.
        for alias in ["akamai", "akamai-cloud", "akamai-object-storage", "linode"] {
            let mut explicit = HashMap::new();
            explicit.insert("region".to_string(), "de-fra-1".to_string());
            let endpoint = apply_s3_profile_defaults(&mut explicit, Some(alias), "");
            assert_eq!(
                endpoint.as_deref(),
                Some("https://de-fra-1.linodeobjects.com"),
                "{alias}"
            );
        }

        let mut imported = HashMap::new();
        apply_s3_profile_defaults(
            &mut imported,
            Some("linode-object-storage"),
            "https://fr-par-1.linodeobjects.com",
        );
        assert_eq!(imported.get("region").map(String::as_str), Some("fr-par-1"));
        assert_eq!(
            imported.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
    }

    #[test]
    fn akamai_profile_imported_by_4_3_1_signs_with_its_endpoint_region() {
        // 4.3.1 stored an rclone Linode remote without a region as
        // `us-east-1`, which is a real Akamai endpoint id (Newark).
        let mut extra = HashMap::new();
        extra.insert("region".to_string(), "us-east-1".to_string());
        extra.insert(
            "endpoint".to_string(),
            "https://de-fra-1.linodeobjects.com".to_string(),
        );
        let endpoint = apply_s3_profile_defaults(
            &mut extra,
            Some("linode-object-storage"),
            "de-fra-1.linodeobjects.com",
        );
        assert_eq!(
            endpoint.as_deref(),
            Some("https://de-fra-1.linodeobjects.com")
        );
        assert_eq!(extra.get("region").map(String::as_str), Some("de-fra-1"));
        assert_eq!(
            extra.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
    }

    #[test]
    fn dosya_preset_resolves_static_endpoint_region_and_path_style() {
        // Dosya: one static endpoint `https://api.dosya.dev/s3`, region
        // us-east-1, path-style. No template, so no region is read back
        // from an endpoint.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("dosya-s3"), "");
        assert_eq!(endpoint.as_deref(), Some("https://api.dosya.dev/s3"));
        assert_eq!(extra.get("region").map(String::as_str), Some("us-east-1"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));
        assert_eq!(
            extra.get(S3_ENDPOINT_SOURCE_META_KEY).map(String::as_str),
            Some("preset")
        );
    }

    #[test]
    fn edge_storage_preset_resolves_static_endpoint_region_and_path_style() {
        // Edge Storage: one static endpoint `https://storage.edge.network`,
        // region us-east-1, path-style.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("edge-storage"), "");
        assert_eq!(endpoint.as_deref(), Some("https://storage.edge.network"));
        assert_eq!(extra.get("region").map(String::as_str), Some("us-east-1"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));
    }

    #[test]
    fn altare_u3_preset_resolves_static_endpoint_auto_region_and_path_style() {
        // Altare U3: one static endpoint `https://u3.altare.global`, the
        // fixed region `auto`, path-style.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("altare-u3"), "");
        assert_eq!(endpoint.as_deref(), Some("https://u3.altare.global"));
        assert_eq!(extra.get("region").map(String::as_str), Some("auto"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));
    }

    #[test]
    fn tigris_preset_resolves_static_endpoint_auto_region_and_virtual_host() {
        // Static endpoint, no template: the manifest default is the only
        // source, region is the fixed `auto`, addressing is virtual-host.
        let mut extra = HashMap::new();
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("tigris"), "");
        assert_eq!(endpoint.as_deref(), Some("https://t3.storage.dev"));
        assert_eq!(extra.get("region").map(String::as_str), Some("auto"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("false"));
        assert_eq!(
            extra.get(S3_ENDPOINT_SOURCE_META_KEY).map(String::as_str),
            Some("preset")
        );

        // A profile saved on the legacy host keeps it (the stored endpoint
        // wins), and still signs with `auto`.
        let mut legacy = HashMap::new();
        legacy.insert(
            "endpoint".to_string(),
            "https://fly.storage.tigris.dev".to_string(),
        );
        let endpoint = apply_s3_profile_defaults(&mut legacy, Some("tigris"), "");
        assert_eq!(endpoint.as_deref(), Some("https://fly.storage.tigris.dev"));
        assert_eq!(legacy.get("region").map(String::as_str), Some("auto"));

        // The same legacy host carried only in the profile host field.
        let mut by_host = HashMap::new();
        let endpoint =
            apply_s3_profile_defaults(&mut by_host, Some("tigris"), "fly.storage.tigris.dev");
        assert_eq!(endpoint.as_deref(), Some("fly.storage.tigris.dev"));
        assert_eq!(by_host.get("region").map(String::as_str), Some("auto"));
        assert_eq!(
            by_host
                .get(S3_PATH_STYLE_SOURCE_META_KEY)
                .map(String::as_str),
            Some("preset")
        );

        // An explicit addressing choice wins over the preset.
        let mut explicit = HashMap::new();
        explicit.insert("path_style".to_string(), "true".to_string());
        apply_s3_profile_defaults(&mut explicit, Some("tigris"), "");
        assert_eq!(explicit.get("path_style").map(String::as_str), Some("true"));
    }

    #[test]
    fn s3_endpoint_carried_in_host_wins_over_the_preset_template() {
        // Cyberduck and restic imports (and older profiles) carry the endpoint
        // only in the profile host. The template used to write
        // `extra["endpoint"]`, which S3Config reads before the host, so an IBM
        // COS bucket in us-south without a region was sent to eu-de, and a
        // Wasabi bucket in eu-central-2 to the region default.
        for (preset, host) in [
            (
                "ibm-cos",
                "s3.us-south.cloud-object-storage.appdomain.cloud",
            ),
            ("wasabi", "s3.eu-central-2.wasabisys.com"),
            (
                "ibm-cos",
                "https://s3.jp-tok.cloud-object-storage.appdomain.cloud",
            ),
        ] {
            let mut extra = HashMap::new();
            let endpoint = apply_s3_profile_defaults(&mut extra, Some(preset), host);
            assert_eq!(endpoint.as_deref(), Some(host), "{preset}");
            assert!(
                !extra.contains_key("endpoint"),
                "{preset}: host must stay the endpoint"
            );
            assert_eq!(
                extra.get(S3_ENDPOINT_SOURCE_META_KEY).map(String::as_str),
                Some("profile")
            );
        }
        // An explicit endpoint option still wins over the host.
        let mut extra = HashMap::new();
        extra.insert(
            "endpoint".to_string(),
            "https://s3.eu-gb.cloud-object-storage.appdomain.cloud".to_string(),
        );
        let endpoint = apply_s3_profile_defaults(
            &mut extra,
            Some("ibm-cos"),
            "s3.us-south.cloud-object-storage.appdomain.cloud",
        );
        assert_eq!(
            endpoint.as_deref(),
            Some("https://s3.eu-gb.cloud-object-storage.appdomain.cloud")
        );
        // An AWS host is not an explicit endpoint: the preset still resolves.
        let mut extra = HashMap::new();
        extra.insert("region".to_string(), "eu-central-1".to_string());
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("wasabi"), "s3.amazonaws.com");
        assert_eq!(
            endpoint.as_deref(),
            Some("https://s3.eu-central-1.wasabisys.com")
        );
    }

    #[test]
    fn s3_region_is_read_back_from_a_regional_endpoint() {
        // Same case table as src/providers/s3ProfileLocation.test.ts.
        for (preset, endpoint, region) in [
            (
                "ibm-cos",
                "s3.us-south.cloud-object-storage.appdomain.cloud",
                Some("us-south"),
            ),
            (
                "ibm-cos",
                "https://s3.eu-gb.cloud-object-storage.appdomain.cloud/bucket",
                Some("eu-gb"),
            ),
            (
                "ibm-cos",
                "https://S3.JP-OSA.cloud-object-storage.appdomain.cloud:443",
                Some("jp-osa"),
            ),
            (
                "wasabi",
                "https://s3.eu-central-2.wasabisys.com",
                Some("eu-central-2"),
            ),
            ("wasabi", "s3.wasabisys.com", None),
            (
                "mega-s4",
                "s3.eu-central-2.s4.mega.io",
                Some("eu-central-2"),
            ),
            (
                "mega-s4",
                "s3.eu-central-1.s4.mega.io",
                Some("eu-central-1"),
            ),
            (
                "mega-s4",
                "https://s3.eu-amsterdam-1.megas4.com",
                Some("eu-amsterdam-1"),
            ),
            (
                "mega-s4",
                "https://S3.CA-VANCOUVER-1.megas4.com:443",
                Some("ca-vancouver-1"),
            ),
            (
                "mega-s4",
                "https://bucket.s3.eu-amsterdam-1.megas4.com",
                None,
            ),
            // Internal and accelerate endpoints (Greptile on #1525).
            (
                "alibaba-oss",
                "https://oss-cn-hangzhou-internal.aliyuncs.com",
                Some("cn-hangzhou"),
            ),
            ("alibaba-oss", "https://oss-accelerate.aliyuncs.com", None),
            (
                "alibaba-oss",
                "https://oss-accelerate-overseas.aliyuncs.com",
                None,
            ),
            ("tencent-cos", "https://cos.accelerate.myqcloud.com", None),
            (
                "ibm-cos",
                "https://s3.private.us-south.cloud-object-storage.appdomain.cloud",
                None,
            ),
            (
                "alibaba-oss",
                "https://oss-eu-central-1.aliyuncs.com",
                Some("eu-central-1"),
            ),
            (
                "tencent-cos",
                "https://cos.eu-frankfurt.myqcloud.com",
                Some("eu-frankfurt"),
            ),
            (
                "digitalocean-spaces",
                "https://fra1.digitaloceanspaces.com",
                Some("fra1"),
            ),
            (
                "digitalocean-spaces",
                "https://bucket.fra1.digitaloceanspaces.com",
                None,
            ),
            (
                "cloudflare-r2",
                "https://abc.r2.cloudflarestorage.com",
                None,
            ),
            ("backblaze", "s3.eu-central-003.backblazeb2.com", None),
            // Tigris has one global region: nothing to read back from either host.
            ("tigris", "https://t3.storage.dev", None),
            ("tigris", "https://fly.storage.tigris.dev", None),
            // Fastly: the region is the first host label. The original regions
            // have no -1 and must not be read as the -1 ones (or the other way
            // round). Same table as s3ProfileLocation.test.ts.
            (
                "fastly",
                "https://us-east.object.fastlystorage.app",
                Some("us-east"),
            ),
            (
                "fastly",
                "https://us-east-1.object.fastlystorage.app",
                Some("us-east-1"),
            ),
            (
                "fastly",
                "https://eu-central.object.fastlystorage.app",
                Some("eu-central"),
            ),
            (
                "fastly",
                "eu-central-1.object.fastlystorage.app",
                Some("eu-central-1"),
            ),
            (
                "fastly",
                "https://JP-CENTRAL-1.object.fastlystorage.app:443",
                Some("jp-central-1"),
            ),
            (
                "fastly",
                "https://bucket.eu-west-1.object.fastlystorage.app",
                None,
            ),
            (
                "wasabi",
                "https://s3.eu-central-2.wasabisys.com",
                Some("eu-central-2"),
            ),
            (
                "wasabi",
                "HTTPS://s3.eu-central-2.wasabisys.com",
                Some("eu-central-2"),
            ),
            // Coritan: the template carries a port, and the endpoint may carry
            // it, a path, or neither. A bucket subdomain is not a region.
            ("coritan", "https://s3.sin.coritan.com:7337", Some("sin")),
            ("coritan", "s3.lhr.coritan.com:7337/bucket", Some("lhr")),
            ("coritan", "https://S3.BOM.coritan.com", Some("bom")),
            ("coritan", "https://bucket.s3.fra.coritan.com:7337", None),
            // Same table as the TS side: a Kelvin sign is not ASCII and does
            // not fold to `k`.
            ("coritan", "https://s3.fra\u{212a}.coritan.com:7337", None),
            // Bundle B-1 template presets: the region is the host label, and
            // a bucket subdomain is not a region.
            (
                "strg",
                "https://s3.eu-central-1.strg.net",
                Some("eu-central-1"),
            ),
            ("strg", "https://S3.US-EAST-1.STRG.NET", Some("us-east-1")),
            ("strg", "https://bucket.s3.eu-central-1.strg.net", None),
            (
                "telnyx",
                "https://us-central-1.telnyxcloudstorage.com",
                Some("us-central-1"),
            ),
            (
                "telnyx",
                "https://ap-southeast-1.telnyxcloudstorage.com",
                Some("ap-southeast-1"),
            ),
            (
                "telnyx",
                "https://bucket.us-central-1.telnyxcloudstorage.com",
                None,
            ),
            ("scaleway", "https://s3.fr-par.scw.cloud", Some("fr-par")),
            ("scaleway", "s3.nl-ams.scw.cloud/bucket", Some("nl-ams")),
            ("scaleway", "https://bucket.s3.fr-par.scw.cloud", None),
            (
                "linode-object-storage",
                "https://de-fra-1.linodeobjects.com",
                Some("de-fra-1"),
            ),
            (
                "linode-object-storage",
                "US-ORD-10.linodeobjects.com:443/bucket",
                Some("us-ord-10"),
            ),
            (
                "linode-object-storage",
                "https://bucket.de-fra-1.linodeobjects.com",
                None,
            ),
            // Static presets have no template: nothing to read back.
            ("dosya-s3", "https://api.dosya.dev/s3", None),
            ("edge-storage", "https://storage.edge.network", None),
            ("altare-u3", "https://u3.altare.global", None),
        ] {
            assert_eq!(
                s3_region_from_endpoint(preset, endpoint).as_deref(),
                region,
                "{preset} {endpoint}"
            );
        }
    }

    /// The same cases as `the final dot of an endpoint host` in
    /// src/providers/s3ProfileLocation.test.ts.
    #[test]
    fn s3_region_ignores_the_final_dot_of_the_endpoint_host() {
        for (preset, endpoint, region) in [
            (
                "linode-object-storage",
                "https://us-east-1.linodeobjects.com.",
                Some("us-east-1"),
            ),
            (
                "linode-object-storage",
                "us-east-1.linodeobjects.com.:443",
                Some("us-east-1"),
            ),
            ("coritan", "https://s3.fra.coritan.com.:7337/", Some("fra")),
            (
                "mega-s4",
                "https://s3.eu-central-1.s4.mega.io.",
                Some("eu-central-1"),
            ),
            ("strg", "s3.us-east-1.strg.com..", Some("us-east-1")),
            (
                "linode-object-storage",
                "bucket.us-east-1.linodeobjects.com.",
                None,
            ),
        ] {
            let mut extra = HashMap::from([
                ("region".to_string(), "stored-1".to_string()),
                ("endpoint".to_string(), endpoint.to_string()),
            ]);
            apply_s3_profile_defaults(&mut extra, Some(preset), "");
            assert_eq!(
                extra.get("region").map(String::as_str),
                region.or(Some("stored-1")),
                "{preset} {endpoint}"
            );
            assert_eq!(
                extra.get("endpoint").map(String::as_str),
                Some(endpoint),
                "the stored endpoint is used as written"
            );
        }
    }

    #[test]
    fn s3_signing_region_follows_an_explicit_endpoint_without_a_stored_region() {
        // An imported IBM profile in us-south must not sign with the eu-de
        // preset default (SigV4 credential scope, CodeRabbit on PR #923).
        let mut extra = HashMap::new();
        apply_s3_profile_defaults(
            &mut extra,
            Some("ibm-cos"),
            "s3.us-south.cloud-object-storage.appdomain.cloud",
        );
        assert_eq!(extra.get("region").map(String::as_str), Some("us-south"));
        assert_eq!(
            extra.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );
        // Stored endpoint option, same rule.
        let mut extra = HashMap::new();
        extra.insert(
            "endpoint".to_string(),
            "https://s3.eu-central-2.wasabisys.com".to_string(),
        );
        apply_s3_profile_defaults(&mut extra, Some("wasabi"), "");
        assert_eq!(
            extra.get("region").map(String::as_str),
            Some("eu-central-2")
        );
        // A stored region the host contradicts loses to the host's (#1506
        // Requested 200: eu-gb cannot sign for the us-south endpoint); an
        // unreadable host keeps the default.
        let mut extra = HashMap::new();
        extra.insert("region".to_string(), "eu-gb".to_string());
        apply_s3_profile_defaults(
            &mut extra,
            Some("ibm-cos"),
            "s3.us-south.cloud-object-storage.appdomain.cloud",
        );
        assert_eq!(extra.get("region").map(String::as_str), Some("us-south"));
        let mut extra = HashMap::new();
        apply_s3_profile_defaults(&mut extra, Some("ibm-cos"), "cos.example.internal");
        assert_eq!(extra.get("region").map(String::as_str), Some("eu-de"));
    }

    /// #1506 Requested 200: an imported region that contradicts the region
    /// the preset's endpoint template names is replaced by the named one; a
    /// matching one, or one beside a host the template does not parse, stays.
    #[test]
    fn the_region_an_endpoint_names_wins_over_a_contradicting_stored_one() {
        let resolve = |provider: &str, endpoint: &str, region: Option<&str>| {
            let mut extra = HashMap::new();
            extra.insert("endpoint".to_string(), endpoint.to_string());
            if let Some(region) = region {
                extra.insert("region".to_string(), region.to_string());
            }
            apply_s3_profile_defaults(&mut extra, Some(provider), "");
            (
                extra.get("region").cloned(),
                extra.get(S3_REGION_SOURCE_META_KEY).cloned(),
            )
        };
        let cases = [
            (
                "wasabi",
                "https://s3.eu-central-1.wasabisys.com",
                Some("us-east-1"),
                "eu-central-1",
                "endpoint",
            ),
            (
                "wasabi",
                "https://s3.eu-central-1.wasabisys.com",
                Some("eu-central-1"),
                "eu-central-1",
                "profile",
            ),
            (
                "wasabi",
                "https://s3.eu-central-1.wasabisys.com",
                Some("EU-CENTRAL-1"),
                // SigV4's scope is case-sensitive: the host's spelling signs.
                "eu-central-1",
                "endpoint",
            ),
            (
                "wasabi",
                "https://s3.eu-central-1.wasabisys.com",
                Some(" eu-central-1 "),
                "eu-central-1",
                "profile",
            ),
            (
                "wasabi",
                "https://s3.eu-central-1.wasabisys.com",
                None,
                "eu-central-1",
                "endpoint",
            ),
            (
                "ibm-cos",
                "https://s3.us-south.cloud-object-storage.appdomain.cloud",
                Some("eu-de"),
                "us-south",
                "endpoint",
            ),
            (
                "digitalocean-spaces",
                "https://fra1.digitaloceanspaces.com",
                Some("us-east-1"),
                "fra1",
                "endpoint",
            ),
            // A host the template does not produce keeps the stored region.
            (
                "wasabi",
                "https://storage.example.com",
                Some("us-west-1"),
                "us-west-1",
                "profile",
            ),
            (
                "wasabi",
                "https://storage.example.com",
                Some(" us-west-1 "),
                "us-west-1",
                "profile",
            ),
            (
                "alibaba-oss",
                "https://oss-cn-hangzhou-internal.aliyuncs.com",
                Some("cn-hangzhou"),
                "cn-hangzhou",
                "profile",
            ),
            (
                "alibaba-oss",
                "https://oss-accelerate.aliyuncs.com",
                Some("cn-shanghai"),
                "cn-shanghai",
                "profile",
            ),
            (
                "alibaba-oss",
                "https://oss-accelerate-overseas.aliyuncs.com",
                Some("cn-shanghai"),
                "cn-shanghai",
                "profile",
            ),
        ];
        for (provider, endpoint, stored, region, source) in cases {
            assert_eq!(
                resolve(provider, endpoint, stored),
                (Some(region.to_string()), Some(source.to_string())),
                "{provider} {endpoint} {stored:?}"
            );
        }
    }

    #[test]
    fn mega_s4_legacy_endpoint_keeps_its_region_and_host() {
        // A saved s4.mega.io host with no stored region must not fall
        // through to us-east-1, and must not be rewritten onto megas4.com.
        let mut extra = HashMap::new();
        let endpoint =
            apply_s3_profile_defaults(&mut extra, Some("mega-s4"), "s3.eu-central-1.s4.mega.io");
        assert_eq!(endpoint.as_deref(), Some("s3.eu-central-1.s4.mega.io"));
        assert_eq!(
            extra.get("region").map(String::as_str),
            Some("eu-central-1")
        );
        assert_eq!(
            extra.get(S3_REGION_SOURCE_META_KEY).map(String::as_str),
            Some("endpoint")
        );

        // Region only, legacy id: expand the legacy template.
        let mut extra = HashMap::new();
        extra.insert("region".to_string(), "ca-west-1".to_string());
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("mega-s4"), "");
        assert_eq!(endpoint.as_deref(), Some("s3.ca-west-1.s4.mega.io"));

        // Region only, current id: expand the current template.
        let mut extra = HashMap::new();
        extra.insert("region".to_string(), "eu-amsterdam-1".to_string());
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("mega-s4"), "");
        assert_eq!(endpoint.as_deref(), Some("s3.eu-amsterdam-1.megas4.com"));

        // A stored endpoint is not migrated.
        let mut extra = HashMap::new();
        extra.insert("region".to_string(), "eu-central-1".to_string());
        extra.insert(
            "endpoint".to_string(),
            "s3.eu-central-1.s4.mega.io".to_string(),
        );
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("mega-s4"), "");
        assert_eq!(endpoint.as_deref(), Some("s3.eu-central-1.s4.mega.io"));
        assert_eq!(
            extra.get("region").map(String::as_str),
            Some("eu-central-1")
        );
    }

    #[test]
    fn webdav_local_bridge_https_profile_maps_to_tls_mode() {
        // Reproduces the Filen Desktop (local WebDAV) profile shape saved by
        // the GUI when the user picks HTTPS in the bridge toggle. Before this
        // commit the CLI and MCP read `webdavScheme` as a literal key and the
        // WebDavConfig auto-scheme picked HTTP for `local.webdav.filen.io`,
        // breaking the connect.
        let profile = json!({
            "options": {
                "webdavScheme": "https",
                "verifyCert": false,
                "anonymous": false,
            }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert_eq!(extra.get("tls_mode").map(String::as_str), Some("https"));
        assert_eq!(extra.get("verify_cert").map(String::as_str), Some("false"));
        assert_eq!(extra.get("anonymous").map(String::as_str), Some("false"));
        assert!(
            !extra.contains_key("webdavScheme"),
            "raw camelCase key must not leak into provider config"
        );
    }

    #[test]
    fn a_profile_never_carries_a_launch_handle_into_a_connection() {
        let mut extra = HashMap::new();
        apply_profile_options(
            &mut extra,
            &json!({"options": {"launchSecret": "0123456789abcdef0123456789abcdef", "launch_secret": "x", "bucket": "b1"}}),
        );
        assert!(!extra.contains_key("launch_secret"), "{extra:?}");
        assert!(!extra.contains_key("launchSecret"), "{extra:?}");
        assert_eq!(extra.get("bucket").map(String::as_str), Some("b1"));
    }

    #[test]
    fn server_credential_reads_bare_and_structured_secrets() {
        assert_eq!(
            parse_server_credential("hunter2", "ale"),
            ("ale".to_string(), "hunter2".to_string())
        );
        assert_eq!(
            parse_server_credential(r#"{"username":"bob","password":"pw"}"#, "ale"),
            ("bob".to_string(), "pw".to_string()),
            "a structured blob must not be sent whole as the password"
        );
        assert_eq!(
            parse_server_credential(r#"{"username":"","access_token":"tok"}"#, "ale"),
            ("ale".to_string(), "tok".to_string())
        );
        assert_eq!(
            parse_server_credential(r#"{"api_key":"key"}"#, "ale"),
            ("ale".to_string(), "key".to_string())
        );
        assert_eq!(
            parse_server_credential(r#""quoted""#, "ale"),
            ("ale".to_string(), "quoted".to_string())
        );
        assert_eq!(
            parse_server_credential(r#""a\"b""#, "ale"),
            ("ale".to_string(), "a\"b".to_string()),
            "an escaped quote in a JSON string is part of the secret"
        );
        assert_eq!(
            parse_server_credential("12345", "ale"),
            ("ale".to_string(), "12345".to_string()),
            "a numeric password is the bare secret"
        );
    }

    /// Owner decision 2026-11-06 (#1506 Requested 198): a saved FTP profile
    /// with no TLS mode requires TLS on every non-GUI surface, as in the GUI;
    /// a mode the profile sets, `none` included, and the imported `ftpsMode`
    /// fallback keep their value.
    #[test]
    fn a_saved_ftp_profile_without_a_tls_mode_requires_tls_like_the_gui() {
        let mode = |profile: serde_json::Value, provider_type: ProviderType| {
            let (extra, _) = profile_connection_extra(&profile, provider_type, "ftp.example.com");
            extra.get("tls_mode").cloned()
        };
        let cases = [
            (json!({"protocol": "ftp"}), ProviderType::Ftp, "explicit"),
            (
                json!({"protocol": "ftp", "options": {}}),
                ProviderType::Ftp,
                "explicit",
            ),
            (
                json!({"protocol": "ftp", "options": {"tlsMode": ""}}),
                ProviderType::Ftp,
                "explicit",
            ),
            (json!({"protocol": "ftps"}), ProviderType::Ftps, "implicit"),
            (
                json!({"protocol": "ftp", "options": {"tlsMode": "none"}}),
                ProviderType::Ftp,
                "none",
            ),
            (
                json!({"protocol": "ftp", "options": {"ftpsMode": "implicit"}}),
                ProviderType::Ftp,
                "implicit",
            ),
            (
                json!({"protocol": "ftp", "options": {"tlsMode": "explicit_if_available", "ftpsMode": "implicit"}}),
                ProviderType::Ftp,
                "explicit_if_available",
            ),
        ];
        for (profile, provider_type, expected) in cases {
            assert_eq!(
                mode(profile.clone(), provider_type).as_deref(),
                Some(expected),
                "{profile}"
            );
        }
        // An empty tlsMode does not hide an imported ftpsMode (CodeRabbit on
        // #1524), whichever order the options come in.
        assert_eq!(
            mode(
                json!({"protocol": "ftp", "options": {"tlsMode": "", "ftpsMode": "none"}}),
                ProviderType::Ftp
            )
            .as_deref(),
            Some("none")
        );
        // The shared loader every temporary provider uses (cross-profile
        // transfers, AI tools) applies the same default.
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &json!({"protocol": "ftp", "options": {}}));
        assert_eq!(extra.get("tls_mode").map(String::as_str), Some("explicit"));
        // Other protocols are not given an FTP mode.
        let mut extra = HashMap::new();
        apply_saved_ftp_tls_default(&mut extra, "sftp");
        assert!(extra.is_empty());
    }

    #[test]
    fn ftp_tls_mode_still_normalizes() {
        // Guard rail: the new webdavScheme branch must not regress the
        // existing FTP/FTPS path that uses tlsMode (explicit/implicit/none).
        let profile = json!({
            "options": {
                "tlsMode": "explicit",
                "verifyCert": true,
            }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert_eq!(extra.get("tls_mode").map(String::as_str), Some("explicit"));
        assert_eq!(extra.get("verify_cert").map(String::as_str), Some("true"));
    }

    #[test]
    fn apply_profile_options_resolves_the_inline_session_token_with_the_shared_selector() {
        // A conflicting camelCase vs snake_case pair resolves identically here
        // and in the backup export (both use inline_s3_session_token), not by
        // map iteration order.
        let mut extra = HashMap::new();
        apply_profile_options(
            &mut extra,
            &json!({"options": {"sessionToken": "CAMEL", "session_token": "SNAKE",
                "region": "us-east-1"}}),
        );
        assert_eq!(
            extra.get("session_token").map(String::as_str),
            Some("CAMEL")
        );
        assert!(
            !extra.contains_key("sessionToken"),
            "the raw camelCase key must not leak into extra: {extra:?}"
        );
        assert_eq!(extra.get("region").map(String::as_str), Some("us-east-1"));

        // A blank camelCase token falls back to the usable snake_case one.
        let mut extra = HashMap::new();
        apply_profile_options(
            &mut extra,
            &json!({"options": {"sessionToken": "  ", "session_token": "SNAKE"}}),
        );
        assert_eq!(
            extra.get("session_token").map(String::as_str),
            Some("SNAKE")
        );

        // No token at all: no session_token key is invented.
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &json!({"options": {"region": "us-east-1"}}));
        assert!(!extra.contains_key("session_token"));
    }

    #[test]
    fn filen_desktop_s3_profile_keeps_endpoint_and_disables_cert_check() {
        // Filen Desktop (local S3) preset shape. apply_profile_options must
        // preserve the endpoint as-is (pass-through) and normalize verifyCert
        // so S3Config.verify_cert is read correctly. apply_s3_profile_defaults
        // must then keep the user-supplied endpoint untouched.
        let profile = json!({
            "providerId": "filen-desktop-s3",
            "options": {
                "endpoint": "https://local.s3.filen.io:1800",
                "region": "filen",
                "bucket": "filen",
                "pathStyle": true,
                "verifyCert": false,
            }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("filen-desktop-s3"), "");
        assert_eq!(endpoint.as_deref(), Some("https://local.s3.filen.io:1800"));
        assert_eq!(extra.get("region").map(String::as_str), Some("filen"));
        assert_eq!(extra.get("bucket").map(String::as_str), Some("filen"));
        assert_eq!(extra.get("path_style").map(String::as_str), Some("true"));
        assert_eq!(extra.get("verify_cert").map(String::as_str), Some("false"));
        assert_eq!(
            extra.get(S3_ENDPOINT_SOURCE_META_KEY).map(String::as_str),
            Some("profile")
        );
    }

    #[test]
    fn s3_cleartext_consent_survives_the_trip_from_the_gui_to_the_provider() {
        // The GUI writes `allowCleartextEndpoint`; `S3Config` reads
        // `allow_cleartext_endpoint`. Without the normalization line the consent
        // is invisible outside the GUI and a deployment the user already
        // accepted stops connecting from the CLI, the MCP pool and schedulers.
        let profile = json!({
            "providerId": "minio",
            "options": { "endpoint": "http://minio.example.com:9000", "allowCleartextEndpoint": true }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert_eq!(
            extra.get("allow_cleartext_endpoint").map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn a_profile_that_never_consented_carries_no_consent_key() {
        let profile = json!({
            "providerId": "minio",
            "options": { "endpoint": "http://minio.example.com:9000" }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert!(!extra.contains_key("allow_cleartext_endpoint"));
    }

    #[test]
    fn r2_profile_without_jurisdiction_resolves_the_default_endpoint() {
        // The regression this guards: every R2 profile saved before the
        // jurisdiction option existed carries no such key, and the template now
        // has a `{jurisdiction}` placeholder. An unresolved placeholder makes
        // `apply_s3_profile_defaults` return None, which would leave those
        // profiles with no endpoint at all.
        let profile = json!({
            "providerId": "cloudflare-r2",
            "options": { "accountId": "a1b2c3d4e5f6", "bucket": "my-r2-bucket" }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("cloudflare-r2"), "");
        assert_eq!(
            endpoint.as_deref(),
            Some("a1b2c3d4e5f6.r2.cloudflarestorage.com")
        );
    }

    #[test]
    fn r2_jurisdiction_selects_its_own_endpoint_host() {
        for (code, expected) in [
            ("eu", "a1b2c3d4e5f6.eu.r2.cloudflarestorage.com"),
            ("us", "a1b2c3d4e5f6.us.r2.cloudflarestorage.com"),
            // Unknown and empty both mean "no jurisdiction": a value this build
            // does not know must not strand the profile without an endpoint.
            ("", "a1b2c3d4e5f6.r2.cloudflarestorage.com"),
            ("mars", "a1b2c3d4e5f6.r2.cloudflarestorage.com"),
            // The user picked it from a list, but a profile can be hand-edited
            // or come from an import, so case is not assumed.
            ("EU", "a1b2c3d4e5f6.eu.r2.cloudflarestorage.com"),
        ] {
            let profile = json!({
                "providerId": "cloudflare-r2",
                "options": {
                    "accountId": "a1b2c3d4e5f6",
                    "bucket": "my-r2-bucket",
                    "jurisdiction": code,
                }
            });
            let mut extra = HashMap::new();
            apply_profile_options(&mut extra, &profile);
            let endpoint = apply_s3_profile_defaults(&mut extra, Some("cloudflare-r2"), "");
            assert_eq!(
                endpoint.as_deref(),
                Some(expected),
                "jurisdiction {:?} resolved to the wrong host",
                code
            );
        }
    }

    #[test]
    fn r2_endpoint_saved_on_the_profile_wins_over_the_jurisdiction() {
        // An endpoint already on the profile is pass-through everywhere else in
        // this function; the jurisdiction must not start overriding it, or a
        // user who unlocked the endpoint field to type a host by hand would
        // have it silently rewritten.
        let profile = json!({
            "providerId": "cloudflare-r2",
            "options": {
                "accountId": "a1b2c3d4e5f6",
                "jurisdiction": "eu",
                "endpoint": "https://r2.example.test",
            }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        let endpoint = apply_s3_profile_defaults(&mut extra, Some("cloudflare-r2"), "");
        assert_eq!(endpoint.as_deref(), Some("https://r2.example.test"));
    }

    #[test]
    fn local_bridge_blank_credentials_default_to_admin() {
        // The headless parity fix (#368): a saved Filen Desktop bridge profile
        // keeps the credential fields blank (the GUI fills admin/admin only at
        // connect time), so the CLI/MCP must inject the same fallback.
        for id in ["filen-desktop-webdav", "filen-desktop-s3"] {
            let mut user = String::new();
            let mut pass = String::new();
            apply_local_bridge_credential_defaults(Some(id), &mut user, &mut pass);
            assert_eq!(
                user, "admin",
                "{id}: blank username should default to admin"
            );
            assert_eq!(
                pass, "admin",
                "{id}: blank password should default to admin"
            );
        }
    }

    #[test]
    fn local_bridge_explicit_credentials_win() {
        // A user who changed the bridge creds in Filen Desktop keeps them.
        let mut user = "alice".to_string();
        let mut pass = "s3cret".to_string();
        apply_local_bridge_credential_defaults(Some("filen-desktop-webdav"), &mut user, &mut pass);
        assert_eq!(user, "alice");
        assert_eq!(pass, "s3cret");
    }

    #[test]
    fn local_bridge_only_one_field_blank_gets_filled() {
        // Only-username-set: blank password fills, username untouched.
        let mut user = "alice".to_string();
        let mut pass = String::new();
        apply_local_bridge_credential_defaults(Some("filen-desktop-s3"), &mut user, &mut pass);
        assert_eq!(user, "alice");
        assert_eq!(pass, "admin");

        // Only-password-set: blank username fills, password untouched.
        let mut user = "   ".to_string(); // whitespace counts as blank
        let mut pass = "keep".to_string();
        apply_local_bridge_credential_defaults(Some("filen-desktop-webdav"), &mut user, &mut pass);
        assert_eq!(user, "admin");
        assert_eq!(pass, "keep");
    }

    #[test]
    fn local_bridge_other_providers_untouched() {
        // Any non-bridge provider id (or none) must never get the admin fallback.
        for id in [Some("custom-s3"), Some("webdav"), Some("filen"), None] {
            let mut user = String::new();
            let mut pass = String::new();
            apply_local_bridge_credential_defaults(id, &mut user, &mut pass);
            assert_eq!(user, "", "{id:?}: username must stay blank");
            assert_eq!(pass, "", "{id:?}: password must stay blank");
        }
    }

    #[test]
    fn s3_sts_assume_role_options_normalize_to_snake_case() {
        // A GUI-saved AWS AssumeRole profile carries camelCase keys; CLI / MCP
        // must see them as the snake_case keys S3Config reads (issue #301).
        let profile = json!({
            "providerId": "amazon-s3",
            "options": {
                "bucket": "data",
                "region": "us-east-1",
                "sessionToken": "FwoGZXIvYXdzEXAMPLE",
                "roleArn": "arn:aws:iam::123456789012:role/Demo",
                "roleExternalId": "ext-42",
                "roleSessionName": "team-sync",
                "roleDurationSeconds": 7200,
            }
        });
        let mut extra = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert_eq!(
            extra.get("session_token").map(String::as_str),
            Some("FwoGZXIvYXdzEXAMPLE")
        );
        assert_eq!(
            extra.get("role_arn").map(String::as_str),
            Some("arn:aws:iam::123456789012:role/Demo")
        );
        assert_eq!(
            extra.get("role_external_id").map(String::as_str),
            Some("ext-42")
        );
        assert_eq!(
            extra.get("role_session_name").map(String::as_str),
            Some("team-sync")
        );
        // Numeric JSON value is serialized to a string for `extra`.
        assert_eq!(
            extra.get("role_duration_seconds").map(String::as_str),
            Some("7200")
        );
    }
}

#[cfg(test)]
mod provider_id_reach_tests {
    use super::{
        apply_profile_options, insert_profile_option, profile_connection_extra,
        profile_server_address,
    };
    use serde_json::json;
    use std::collections::HashMap;

    /// The MCP pool, a scheduler and a benchmark all build `extra` from a saved
    /// profile with no connection form in the picture, so anything the GUI adds
    /// on the side is missing there. The preset id is one of those things, and
    /// Swift now depends on it to know that a provider's object store has no
    /// TLS. Pin that `apply_profile_options` alone is enough.
    #[test]
    fn a_profile_with_no_form_still_carries_the_preset_id_both_ways() {
        let profile = serde_json::json!({
            "providerId": "blomp",
            "options": {}
        });
        let mut extra: HashMap<String, String> = HashMap::new();
        apply_profile_options(&mut extra, &profile);

        assert_eq!(extra.get("provider_id").map(String::as_str), Some("blomp"));
        assert_eq!(
            extra
                .get(crate::providers::mega_df::PROVIDER_ID_META_KEY)
                .map(String::as_str),
            Some("blomp")
        );

        // And that is exactly what Swift needs to keep a saved Blomp profile
        // working over a surface that never sees the GUI.
        let config = crate::providers::ProviderConfig {
            name: "Blomp".to_string(),
            provider_type: crate::providers::ProviderType::Swift,
            host: "https://authenticate.blomp.com".to_string(),
            port: None,
            username: Some("user".to_string()),
            password: Some("pw".to_string()),
            initial_path: None,
            extra,
        };
        let swift = crate::providers::swift::SwiftConfig::from_provider_config(&config)
            .expect("swift config");
        assert!(swift.allow_cleartext_storage_endpoint);
    }

    #[test]
    fn a_saved_profile_carries_its_id_into_extra() {
        let profile = serde_json::json!({
            "id": "srv_1771799399856_swqija1mi",
            "protocol": "jottacloud",
            "options": {}
        });
        let mut extra: HashMap<String, String> = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert_eq!(
            extra.get("profile_id").map(String::as_str),
            Some("srv_1771799399856_swqija1mi")
        );
    }

    #[test]
    fn options_cannot_override_the_saved_profile_id() {
        let profile = serde_json::json!({
            "id": "srv_real",
            "protocol": "jottacloud",
            "options": { "profile_id": "srv_attacker", "profileId": "srv_attacker_camel" }
        });
        let mut extra: HashMap<String, String> = HashMap::new();
        apply_profile_options(&mut extra, &profile);
        assert_eq!(
            extra.get("profile_id").map(String::as_str),
            Some("srv_real")
        );
    }

    #[test]
    fn insert_profile_option_drops_options_borne_profile_id() {
        let mut extra = HashMap::new();
        insert_profile_option(&mut extra, "profile_id", &json!("srv_attacker"));
        insert_profile_option(&mut extra, "profileId", &json!("srv_attacker_camel"));
        insert_profile_option(&mut extra, "bucket", &json!("ok"));
        assert!(!extra.contains_key("profile_id"));
        assert_eq!(extra.get("bucket").map(String::as_str), Some("ok"));
    }

    #[test]
    fn inject_vault_s3_session_token_fails_closed_on_read_error_or_missing_required_token() {
        use crate::profile_loader::inject_vault_s3_session_token;
        use crate::providers::ProviderType;

        // Vault read error is always propagated, never swallowed.
        let mut extra = HashMap::new();
        let err = inject_vault_s3_session_token(
            ProviderType::S3,
            Some("srv_sts"),
            false,
            &mut extra,
            |_| Err("keystore decryption failed".to_string()),
        )
        .unwrap_err();
        assert!(err.contains("keystore decryption failed"), "{err}");
        assert!(!extra.contains_key("session_token"));

        // Required stored token missing fails closed.
        let mut extra = HashMap::new();
        let err = inject_vault_s3_session_token(
            ProviderType::S3,
            Some("srv_sts"),
            true,
            &mut extra,
            |_| Ok(None),
        )
        .unwrap_err();
        assert!(err.contains("missing from the vault"), "{err}");

        // Long-lived profile (requires_stored_token = false) with no token succeeds.
        let mut extra = HashMap::new();
        inject_vault_s3_session_token(
            ProviderType::S3,
            Some("srv_static"),
            false,
            &mut extra,
            |_| Ok(None),
        )
        .unwrap();
        assert!(!extra.contains_key("session_token"));

        // Present vaulted token is injected under `session_token`.
        let mut extra = HashMap::new();
        inject_vault_s3_session_token(ProviderType::S3, Some("srv_sts"), true, &mut extra, |key| {
            assert_eq!(key, "aws_session_token_srv_sts");
            Ok(Some("TOK-FROM-VAULT".to_string()))
        })
        .unwrap();
        assert_eq!(
            extra.get("session_token").map(String::as_str),
            Some("TOK-FROM-VAULT")
        );

        // Explicit session_token wins without consulting the vault.
        let mut extra = HashMap::from([("session_token".to_string(), "TOK-EXPLICIT".to_string())]);
        inject_vault_s3_session_token(ProviderType::S3, Some("srv_sts"), true, &mut extra, |_| {
            Err("should not be called".to_string())
        })
        .unwrap();
        assert_eq!(
            extra.get("session_token").map(String::as_str),
            Some("TOK-EXPLICIT")
        );
    }

    #[test]
    fn an_empty_branch_option_never_overrides_the_host_branch_or_existing_branch() {
        use crate::providers::{ProviderConfig, ProviderType};
        for (protocol, kind, host) in [
            ("github", ProviderType::GitHub, "owner/repo@release"),
            (
                "gitlab",
                ProviderType::GitLab,
                "gitlab.test/group/repo@release",
            ),
        ] {
            // `githubBranch: ""` must leave `branch` out so `@release` wins.
            let profile = json!({"id": "p", "name": "P", "protocol": protocol,
                "host": host, "username": "u", "options": {"githubBranch": ""}});
            let (extra, _) = profile_connection_extra(&profile, kind, host);
            assert!(!extra.contains_key("branch"), "{protocol}: {extra:?}");
            let config = ProviderConfig {
                name: "P".into(),
                provider_type: kind,
                host: host.into(),
                port: Some(443),
                username: None,
                password: Some("token".into()),
                initial_path: None,
                extra,
            };
            let branch = if kind == ProviderType::GitHub {
                crate::providers::github::GitHubConfig::from_provider_config(&config)
                    .unwrap()
                    .branch
            } else {
                crate::providers::gitlab::GitLabConfig::from_provider_config(&config)
                    .unwrap()
                    .branch
            };
            assert_eq!(branch, "release", "{protocol} host @release branch");

            // An empty `githubBranch` does not clobber an explicit `branch`, and a
            // direct empty `branch` is skipped in any key order.
            for options in [
                json!({"branch": "keep", "githubBranch": ""}),
                json!({"githubBranch": "", "branch": "keep"}),
            ] {
                let profile = json!({"id": "p", "name": "P", "protocol": protocol,
                    "host": host, "username": "u", "options": options});
                let (extra, _) = profile_connection_extra(&profile, kind, host);
                assert_eq!(
                    extra.get("branch").map(String::as_str),
                    Some("keep"),
                    "{protocol} explicit branch kept: {options}"
                );
            }

            // A non-empty `githubBranch` still reaches `extra.branch`.
            let profile = json!({"id": "p", "name": "P", "protocol": protocol,
                "host": "owner/repo", "username": "u", "options": {"githubBranch": "dev"}});
            let (extra, _) = profile_connection_extra(&profile, kind, "owner/repo");
            assert_eq!(extra.get("branch").map(String::as_str), Some("dev"));
        }
    }

    #[test]
    fn profile_server_address_selects_host_then_server() {
        assert_eq!(
            profile_server_address(&json!({"host": "https://h.test", "server": "s.test"})),
            "https://h.test"
        );
        assert_eq!(
            profile_server_address(&json!({"host": "  ", "server": "https://s.test/auth"})),
            "https://s.test/auth"
        );
        assert_eq!(
            profile_server_address(&json!({"host": "", "server": ""})),
            ""
        );
        assert_eq!(
            profile_server_address(&json!({"server": "only-server.test"})),
            "only-server.test"
        );
    }
}
