// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroFTP Server Profile Export/Import
// Encrypted backup/restore using AES-256-GCM + Argon2id
// File format: .aeroftp (JSON envelope with encrypted payload)

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

const FILE_VERSION: u32 = 1;

// ============ Error Types ============

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("Invalid password")]
    InvalidPassword,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("Encryption error: {0}")]
    Encryption(String),
    #[error("Unsupported file version: {0}")]
    UnsupportedVersion(u32),
}

// ============ File Format ============

#[derive(Serialize, Deserialize)]
struct ExportFile {
    version: u32,
    salt: Vec<u8>,
    nonce: Vec<u8>,
    encrypted_payload: Vec<u8>,
    metadata: ExportMetadata,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExportMetadata {
    pub export_date: String,
    pub aeroftp_version: String,
    pub server_count: u32,
    pub has_credentials: bool,
}

#[derive(Serialize, Deserialize)]
struct ExportPayload {
    servers: Vec<ServerProfileExport>,
    /// Map of `profile_id` → encrypted provider tokens bound to that profile.
    /// Currently carries OAuth2 blobs (Google, Dropbox, OneDrive, Box, pCloud,
    /// Zoho, Yandex, Google Photos) and the Jottacloud OIDC refresh token, so
    /// importing a profile on a fresh device reconnects without a re-auth
    /// round-trip. `#[serde(default)]` keeps legacy `.aeroftp` files (file
    /// version 1, exported before issue #214) importable without changes.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    provider_secrets: HashMap<String, ProviderSecrets>,
}

/// Per-profile bundle of provider-specific encrypted tokens. Each field is
/// the JSON string the vault stored under its respective key, copied verbatim
/// so the destination device can write it back without re-parsing. Issue
/// #214.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProfileAuthSecrets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_pem: Option<String>,
}

impl ProfileAuthSecrets {
    pub fn entries(&self) -> [(&'static str, Option<&str>); 3] {
        let [config, token, pem] = crate::profile_auth::DURABLE_KEY_PREFIXES;
        [
            (config, self.config.as_deref()),
            (token, self.github_token.as_deref()),
            (pem, self.github_pem.as_deref()),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.entries().iter().all(|(_, value)| value.is_none())
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSecrets {
    /// Serialized `StoredTokens` JSON for OAuth2 providers (`oauth_<provider>`
    /// vault format). Absent when the profile is not OAuth-based.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<String>,
    /// Serialized refresh-token JSON for Jottacloud (`jottacloud_refresh`
    /// vault format). Absent when the profile is not a Jotta profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jotta_refresh: Option<String>,
    /// CWP-20B: the crypt-overlay password (`aerocrypt_overlay_pw_<id>`) so a
    /// Crypt profile reconnects on a fresh device without re-entering it. Shared
    /// by BOTH overlay kinds (native AeroCrypt and interop rclone-crypt). Absent
    /// for non-crypt profiles or when credentials are excluded from the export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aerocrypt_overlay_pw: Option<String>,
    /// CWP-20B: the crypt-overlay salt (`aerocrypt_overlay_salt_<id>`). For
    /// rclone-crypt this is the second password (password2); native AeroCrypt
    /// leaves it unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aerocrypt_overlay_salt: Option<String>,
    /// AeroCrypt keyfile PATH (`aerocrypt_overlay_keyfile_path_<id>`) for a v3
    /// overlay created with a keyfile second factor. This is a filesystem
    /// reference, NOT the keyfile contents (the keyfile itself, the extra factor
    /// you hold, is never exported). On import the path is restored verbatim but
    /// may not exist on the destination device, so the UI must validate it and
    /// prompt the user to re-point. A keyfile vault fails closed if the keyfile is
    /// missing (never a silent password-only fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aerocrypt_overlay_keyfile_path: Option<String>,
    /// Headerless AeroCrypt public config JSON
    /// (`aerocrypt_overlay_config_<id>`). This is the same public OverlayConfig
    /// JSON a headed vault writes to `.aeroftp-crypt.json`, including its local
    /// config MAC, copied verbatim so headed and headerless unlock use the same
    /// parser and verifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aerocrypt_overlay_config: Option<String>,
    /// Issue #215 Caveat A: per-protocol credential snapshots
    /// (`server_modes_<id>` vault JSON) so a one-account-many-protocols profile
    /// keeps each mode's saved credentials across export/import. Single-use
    /// secrets (TOTP/STS) are already stripped at write time by
    /// `modeCredentialStore.stripSingleUseSecrets`, so this blob never carries
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_credentials: Option<String>,
    /// #128-D: the BYO OAuth app `client_id` recovered from an imported rclone
    /// remote (`oauth_<provider>_client_id` vault singleton). AeroFTP mints its
    /// OAuth tokens with the user's own app, so rclone can only refresh them
    /// when it carries the same client_id/secret; recovering them on import
    /// lets a fresh device reconnect without re-entering the app credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    /// #128-D: the BYO OAuth app `client_secret` recovered from an imported
    /// rclone remote (`oauth_<provider>_client_secret` vault singleton).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_secret: Option<String>,
    /// Zoho WorkDrive data-centre region (`oauth_zohoworkdrive_region` vault
    /// singleton). It selects the API host, so an import that defaulted it back
    /// to `us` pointed a European or Indian account at the wrong data centre.
    /// Absent for providers that have no region singleton.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_region: Option<String>,
    /// Issue #230: the per-profile Filen CLI API key (`filen_api_key_<id>` vault
    /// entry). This long-lived secret is NEVER persisted on the saved profile
    /// (`options.filen_api_key` is transient, stripped to the vault on save), so
    /// the `.aeroftp` profile export dropped it before this field: a re-imported
    /// Filen profile silently fell back to password + TOTP. Absent for non-Filen
    /// profiles or when credentials are excluded from the export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filen_api_key: Option<String>,
    /// Per-profile AWS STS session token (`aws_session_token_<id>` vault entry).
    /// Imported STS tokens move out of `options.sessionToken` into the vault so
    /// they never sit in plaintext profile metadata; carrying them here keeps
    /// credential-enabled `.aeroftp` backups restorable into an empty vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_session_token: Option<String>,
    /// OneDrive Graph drive id captured at connect (`onedrive_drive_id_<id>`).
    /// Like the Filen key it lives only in the vault, not on the profile, so the
    /// export dropped it; carried here so a re-import is a complete snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onedrive_drive_id: Option<String>,
    /// OneDrive Graph drive type captured at connect (`onedrive_drive_type_<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onedrive_drive_type: Option<String>,
    /// The native Proton Drive session (`proton_native_session_<id>`): API
    /// tokens plus the key password the browser sign-in handed over, as the
    /// vault stores it. It travels like every other per-profile secret (owner
    /// decision 2026-10-17). Proton rotates the refresh token, so after an
    /// import the copy that refreshes first keeps the session and the other
    /// signs in again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proton_native_session: Option<String>,
    /// Durable headless authorization only. PKCE, pending request tokens and
    /// connection deadlines must never be exported or copied to another ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_auth: Option<ProfileAuthSecrets>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ServerProfileExport {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub host: String,
    pub port: u32,
    #[serde(default)]
    pub username: String,
    pub protocol: Option<String>,
    pub initial_path: Option<String>,
    pub local_initial_path: Option<String>,
    pub color: Option<String>,
    pub last_connected: Option<String>,
    pub options: Option<serde_json::Value>,
    pub provider_id: Option<String>,
    pub credential: Option<String>,
    pub has_stored_credential: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_stored_session_token: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url_base: Option<String>,
    /// User-chosen custom icon (base64 data URL). Top-level `ServerProfile`
    /// field (NOT inside `options`), so it needs an explicit slot here or the
    /// export drops it. Cosmetic; `#[serde(default)]` keeps older files loading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_icon_url: Option<String>,
    /// Auto-detected project favicon (base64 data URL). Same top-level story as
    /// `custom_icon_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
    /// Suppress the classic-fallback (delta-eligibility) modal for this saved
    /// server. Top-level `ServerProfile` preference; without this slot the user
    /// is re-prompted after an import for a modal they had silenced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_delta_eligibility_prompt: Option<bool>,
    /// CWP-20B round-trip: the crypt-overlay binding (`AeroCryptOverlayBinding`:
    /// kind + remoteScope + filename/dir settings). Without this an exported
    /// Crypt profile silently re-imported as plaintext (the binding lived only in
    /// a frontend field this struct dropped). Carried verbatim as JSON;
    /// `#[serde(default)]` keeps pre-CWP-20B `.aeroftp` files importable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aero_crypt_overlay: Option<serde_json::Value>,
    /// Mirrors `ServerProfile.hasStoredAeroCryptPassword` /
    /// `hasStoredAeroCryptSalt`; on import these are corrected to reflect whether
    /// the secret was actually restored (see `import_server_profiles`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_stored_aero_crypt_password: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_stored_aero_crypt_salt: Option<bool>,
    /// Mirrors whether a keyfile PATH is on file for this AeroCrypt overlay; on
    /// import corrected to reflect whether the path was actually restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_stored_aero_crypt_keyfile_path: Option<bool>,
    /// Issue #215 Caveat A: round-trip the opt-in so an imported profile
    /// re-hydrates its per-mode snapshots (ConnectionScreen reads
    /// `profile.persistModeCredentials` before loading `server_modes_<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_mode_credentials: Option<bool>,
    /// The derived answer of whether the Jianguoyun account has a real
    /// top-level `dav` folder (`jianguoyun_dav_folder::FIELD`). It is a fact
    /// about the server account, so it travels with the profile unchanged.
    /// Read leniently (review on #1712, M01): only `present` and `absent`
    /// are kept, and any other value (a number, an object) reads as no
    /// answer instead of failing the import with an error that would echo it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "answer_or_none"
    )]
    pub jianguoyun_dav_folder: Option<String>,
}

/// A `jianguoyunDavFolder` value from a backup: `present` or `absent`, any
/// other value none. It never fails on the value, so no error can carry it.
/// The value is taken as raw JSON text, which the parser skips without
/// decoding it: no number is converted (`1e400` is past `f64` and would fail
/// the whole import with `NumberOutOfRange`) and no structure is built (a
/// deeply nested array would hit the recursion limit). Only a string is
/// decoded; any other value reads as no answer.
fn answer_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let raw = <Box<serde_json::value::RawValue> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(answer_of_raw(raw.get()))
}

/// [`answer_or_none`] on the raw JSON text of the value.
fn answer_of_raw(raw: &str) -> Option<String> {
    let raw = raw.trim_start();
    if !raw.starts_with('"') {
        return None;
    }
    let text: String = serde_json::from_str(raw).ok()?;
    crate::jianguoyun_dav_folder::answer_value(&text).map(str::to_string)
}

/// Whether an endpoint would need the profile's explicit cleartext consent to
/// connect: plain HTTP, and not on this machine.
///
/// The one place that decides it, so the import listing and the S3 provider
/// cannot drift into disagreeing about which endpoints are a problem.
pub fn endpoint_needs_cleartext_consent(endpoint: Option<&str>) -> bool {
    let Some(endpoint) = endpoint.map(str::trim).filter(|e| !e.is_empty()) else {
        return false;
    };
    endpoint.to_ascii_lowercase().starts_with("http://")
        && !crate::util::endpoint_stays_on_this_machine(endpoint)
}

/// The `host[:port]` of `endpoint`, without the user, the path or the query it
/// may carry, for a message that names the server.
pub fn endpoint_authority(endpoint: &str) -> String {
    reqwest::Url::parse(endpoint.trim())
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .unwrap_or_else(|| "?".to_string())
}

/// The address a profile sends its credentials to, where a plain-HTTP one
/// needs the profile's consent: the S3 endpoint, or the Swift sign-in address.
pub fn cleartext_consent_address<'a>(
    protocol: Option<&str>,
    host: &'a str,
    options: Option<&'a serde_json::Value>,
) -> Option<&'a str> {
    let swift = protocol
        .and_then(crate::connection_manifest::connection_spec)
        .is_some_and(|spec| spec.token == "swift");
    let endpoint = options
        .and_then(|o| o.get("endpoint"))
        .and_then(|v| v.as_str());
    if swift {
        // As `profile_connection_extra` resolves it: a host without a scheme
        // gives way to a full URL saved as the endpoint.
        return endpoint
            .filter(|url| {
                !host.contains("://") && (url.starts_with("http://") || url.starts_with("https://"))
            })
            .or(Some(host));
    }
    endpoint
}

impl ServerProfileExport {
    /// A note for the import listing when this profile would reach a cleartext
    /// endpoint that is not on this machine.
    ///
    /// The import is where the problem is still legible: the endpoint comes from
    /// another tool's configuration file, so the user has not looked at its
    /// scheme and may never look at it, while the refusal at connect time can
    /// land weeks later when nobody remembers where the profile came from. The
    /// note says what it is; consent stays an explicit act on the profile, so
    /// nothing here sets it.
    pub fn cleartext_endpoint_note(&self) -> &'static str {
        let endpoint =
            cleartext_consent_address(self.protocol.as_deref(), &self.host, self.options.as_ref());
        if endpoint_needs_cleartext_consent(endpoint) {
            " [cleartext endpoint]"
        } else {
            ""
        }
    }
}

// ============ Export/Import ============

/// Keys under `ServerProfileExport.options` that carry long-lived secrets
/// (password-equivalent material). Stripped when the user unticks "include
/// credentials", and counted toward `has_credentials` when they remain.
pub const OPTIONS_SECRET_KEYS: &[&str] = &[
    "totp_secret",
    "key_passphrase",
    "sessionToken",
    // snake_case spelling of the same inline AWS STS token
    // (`extract_and_strip_inline_s3_session_token` accepts both): a legacy
    // options blob carrying `session_token` is secret too.
    "session_token",
    "sasToken",
    "clientSecret",
    "client_secret",
    "secret_key",
    "secretKey",
    "access_key_secret",
    "password",
    "passphrase",
    "privateKey",
    "private_key",
    "api_key",
    "apiKey",
    "token",
    "refresh_token",
    "refreshToken",
    // rclone-crypt password material: a copied or credential-free profile
    // must not carry the secret that decrypts the remote (Copy User, #347).
    "rcloneCryptPassword",
    "rcloneCryptPassword2",
    // SECVAL-A lead 6 (candidate fix): the AeroShare DocTicket of a received
    // drive (namespace id + publisher node id + relay + direct addresses). A
    // holder can sync the iroh doc: plaintext file names, sizes, the
    // publisher's addresses. Not content: the key is in the sealed capability.
    "peerTicket",
    // The native Proton Drive session, injected into a copy of the options
    // only on the rclone export path (`inject_rclone_proton_export_options`).
    "proton_native_session",
    // Bridge-imported secrets moved into the vault on save (`rclone_import`
    // crypt password/salt and Filen CLI API key). Unified here so every
    // export/redaction path strips the exact same canonical list (AWS-10).
    "rcloneCryptPassword",
    "rcloneCryptPassword2",
    "filen_api_key",
];

/// Remove options-borne secrets in place. No-op when `options` is absent or
/// not a JSON object.
pub fn strip_options_borne_secrets(options: &mut Option<serde_json::Value>) {
    let Some(value) = options.as_mut() else {
        return;
    };
    let Some(map) = value.as_object_mut() else {
        return;
    };
    for key in OPTIONS_SECRET_KEYS {
        map.remove(*key);
    }
    if map.is_empty() {
        *options = None;
    }
}

fn options_carry_secrets(options: &Option<serde_json::Value>) -> bool {
    let Some(value) = options.as_ref() else {
        return false;
    };
    let Some(map) = value.as_object() else {
        return false;
    };
    OPTIONS_SECRET_KEYS.iter().any(|k| {
        map.get(*k)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
            || map
                .get(*k)
                .is_some_and(|v| !v.is_null() && v.as_str().is_none())
    })
}

pub fn export_profiles(
    servers: Vec<ServerProfileExport>,
    provider_secrets: HashMap<String, ProviderSecrets>,
    password: &str,
    file_path: &Path,
) -> Result<ExportMetadata, ExportError> {
    // A2-06: Use strong KDF (128 MiB): same strength as vault
    let salt = crate::crypto::random_bytes(32);
    let key = crate::crypto::derive_key_strong(password, &salt).map_err(ExportError::Encryption)?;

    // Issue #214/#215: the "has credentials" badge must reflect EVERY secret a
    // profile can carry, not only OAuth/Jotta tokens. A profile whose only
    // saved secret is a crypt-overlay password (CWP-20B) or a per-protocol
    // snapshot (#215 `mode_credentials`) still contains credentials, so the
    // import preview should say so. Options-borne secrets (TOTP seed, key
    // passphrase, SAS token, …) count the same way when they were left in.
    let any_provider_secret = provider_secrets.values().any(|s| {
        s.oauth.is_some()
            || s.jotta_refresh.is_some()
            || s.aerocrypt_overlay_pw.is_some()
            || s.aerocrypt_overlay_salt.is_some()
            || s.aerocrypt_overlay_keyfile_path.is_some()
            || s.aerocrypt_overlay_config.is_some()
            || s.mode_credentials.is_some()
            // BYO OAuth app credentials (#128-D): a file that carries only the
            // client_secret (or client_id) is still not credential-free.
            || s.oauth_client_id.is_some()
            || s.oauth_client_secret.is_some()
            || s.filen_api_key.is_some()
            || s.aws_session_token.is_some()
            || s.onedrive_drive_id.is_some()
            || s.onedrive_drive_type.is_some()
            || s.proton_native_session.is_some()
            || s.profile_auth.as_ref().is_some_and(|auth| !auth.is_empty())
    });
    let any_options_secret = servers.iter().any(|s| options_carry_secrets(&s.options));
    let metadata = ExportMetadata {
        export_date: chrono::Utc::now().to_rfc3339(),
        aeroftp_version: env!("CARGO_PKG_VERSION").to_string(),
        server_count: servers.len() as u32,
        // Issue #214: the "has credentials" badge in the import dialog now
        // also reflects OAuth / Jotta refresh tokens, not only password blobs.
        has_credentials: servers.iter().any(|s| s.credential.is_some())
            || any_provider_secret
            || any_options_secret,
    };

    let payload = ExportPayload {
        servers,
        provider_secrets,
    };
    let payload_json = serde_json::to_vec(&payload)?;

    let nonce = crate::crypto::random_bytes(12);
    let encrypted = crate::crypto::encrypt_aes_gcm(&key, &nonce, &payload_json)
        .map_err(ExportError::Encryption)?;

    let export_file = ExportFile {
        version: FILE_VERSION,
        salt,
        nonce,
        encrypted_payload: encrypted,
        metadata: metadata.clone(),
    };

    let file_data = serde_json::to_vec_pretty(&export_file)?;
    // A2-08: Atomic write (temp+rename) + secure permissions
    let tmp_path = file_path.with_extension("tmp");
    std::fs::write(&tmp_path, &file_data)?;
    std::fs::rename(&tmp_path, file_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file_path, std::fs::Permissions::from_mode(0o600));
    }

    Ok(metadata)
}

/// Triple returned by `import_profiles`: the decrypted server list, the
/// per-profile provider tokens (OAuth and Jotta refresh, may be empty for
/// legacy v1 exports) and the public envelope metadata.
pub type ImportedProfiles = (
    Vec<ServerProfileExport>,
    HashMap<String, ProviderSecrets>,
    ExportMetadata,
);

pub fn import_profiles(file_path: &Path, password: &str) -> Result<ImportedProfiles, ExportError> {
    import_profiles_from_bytes(&std::fs::read(file_path)?, password)
}

/// [`import_profiles`] on bytes the caller already read, so one read can be
/// both hashed and decrypted: the import a user confirms then works on the
/// exact file the preview showed (Greptile on #1524).
pub fn import_profiles_from_bytes(
    file_data: &[u8],
    password: &str,
) -> Result<ImportedProfiles, ExportError> {
    let export_file: ExportFile = serde_json::from_slice(file_data)?;

    if export_file.version > FILE_VERSION {
        return Err(ExportError::UnsupportedVersion(export_file.version));
    }

    // A2-06: Try strong KDF first (128 MiB, new exports), fall back to legacy (64 MiB) for old files
    let key_strong = crate::crypto::derive_key_strong(password, &export_file.salt)
        .map_err(ExportError::Encryption)?;
    let payload_json = match crate::crypto::decrypt_aes_gcm(
        &key_strong,
        &export_file.nonce,
        &export_file.encrypted_payload,
    ) {
        Ok(data) => data,
        Err(_) => {
            let key_legacy = crate::crypto::derive_key(password, &export_file.salt)
                .map_err(ExportError::Encryption)?;
            crate::crypto::decrypt_aes_gcm(
                &key_legacy,
                &export_file.nonce,
                &export_file.encrypted_payload,
            )
            .map_err(|_| ExportError::InvalidPassword)?
        }
    };

    let payload: ExportPayload = serde_json::from_slice(&payload_json)?;

    Ok((
        payload.servers,
        payload.provider_secrets,
        export_file.metadata,
    ))
}

// Crypto primitives shared via crate::crypto module

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_server(id: &str, protocol: &str) -> ServerProfileExport {
        ServerProfileExport {
            id: id.to_string(),
            name: format!("Test {}", protocol),
            host: format!("{}.example.com", protocol),
            port: 443,
            username: "user@example.com".to_string(),
            protocol: Some(protocol.to_string()),
            initial_path: None,
            local_initial_path: None,
            color: None,
            last_connected: None,
            options: None,
            provider_id: None,
            credential: None,
            has_stored_credential: None,
            has_stored_session_token: None,
            public_url_base: None,
            custom_icon_url: None,
            favicon_url: None,
            skip_delta_eligibility_prompt: None,
            aero_crypt_overlay: None,
            has_stored_aero_crypt_password: None,
            has_stored_aero_crypt_salt: None,
            has_stored_aero_crypt_keyfile_path: None,
            persist_mode_credentials: None,
            jianguoyun_dav_folder: None,
        }
    }

    /// The Jianguoyun `dav` probe answer is stored under
    /// `jianguoyunDavFolder` on the profile; the export file keeps it under
    /// the same key so a moved vault does not lose the answer.
    #[test]
    fn export_keeps_the_jianguoyun_dav_folder_answer() {
        let mut server = sample_server("srv_dav", "webdav");
        server.jianguoyun_dav_folder = Some("present".to_string());
        let file = serde_json::to_value(std::slice::from_ref(&server)).unwrap();
        assert_eq!(file[0]["jianguoyunDavFolder"], "present");

        let parsed: ServerProfileExport =
            serde_json::from_value(file[0].clone()).expect("export field round-trips");
        assert_eq!(parsed.jianguoyun_dav_folder.as_deref(), Some("present"));
    }

    /// M01 (review on #1712): an encrypted backup whose
    /// `jianguoyunDavFolder` holds a number or an object imports with no
    /// answer for that profile, and nothing about the value reaches the
    /// result (no error, no echo); `present` and `absent` stay the only
    /// answers read.
    #[test]
    fn an_import_never_echoes_a_malformed_dav_answer() {
        let password = "fixture backup password";
        let file_with = |answer: serde_json::Value| {
            let mut server = serde_json::to_value(sample_server("srv_dav", "webdav")).unwrap();
            server["jianguoyunDavFolder"] = answer;
            let payload = serde_json::to_vec(&serde_json::json!({ "servers": [server] })).unwrap();
            let salt = crate::crypto::random_bytes(32);
            let key = crate::crypto::derive_key_strong(password, &salt).unwrap();
            let nonce = crate::crypto::random_bytes(12);
            let encrypted_payload = crate::crypto::encrypt_aes_gcm(&key, &nonce, &payload).unwrap();
            serde_json::to_vec(&ExportFile {
                version: FILE_VERSION,
                salt,
                nonce,
                encrypted_payload,
                metadata: ExportMetadata {
                    export_date: "2026-12-12T00:00:00Z".into(),
                    aeroftp_version: "test".into(),
                    server_count: 1,
                    has_credentials: false,
                },
            })
            .unwrap()
        };
        for (answer, expected) in [
            (serde_json::json!(123456789), None),
            (serde_json::json!({ "secret": "123456789" }), None),
            (serde_json::json!("123456789"), None),
            (serde_json::json!("present"), Some("present")),
            (serde_json::json!("absent"), Some("absent")),
        ] {
            let imported = import_profiles_from_bytes(&file_with(answer.clone()), password);
            let (servers, _, _) = match imported {
                Ok(imported) => imported,
                Err(error) => {
                    let text = error.to_string();
                    assert!(!text.contains("123456789"), "the value was echoed: {text}");
                    panic!("the import failed on {answer}: {text}");
                }
            };
            assert_eq!(
                servers[0].jianguoyun_dav_folder.as_deref(),
                expected,
                "{answer}"
            );
        }
    }

    /// A `jianguoyunDavFolder` nested deeper than the JSON parser's recursion
    /// limit, or a number past `f64` (`1e400`), must not fail the whole
    /// import (preview and import both read through
    /// `import_profiles_from_bytes`): the field is classified from its raw
    /// text without decoding it, so any value but a string reads as no
    /// answer, while `present` and `absent` still read (round 7 review on
    /// #1712).
    #[test]
    fn a_deeply_nested_dav_answer_does_not_fail_the_import() {
        let password = "fixture backup password";
        let file_with_raw_answer = |raw_answer: &str| {
            // Splice the raw answer into the payload unquoted, so it can be
            // an array instead of a string.
            let mut server = serde_json::to_value(sample_server("srv_dav", "webdav")).unwrap();
            server
                .as_object_mut()
                .unwrap()
                .remove("jianguoyunDavFolder");
            let body = server.to_string();
            let body = body.trim_end_matches('}');
            let payload_text =
                format!(r#"{{"servers":[{body},"jianguoyunDavFolder":{raw_answer}}}]}}"#);
            let salt = crate::crypto::random_bytes(32);
            let key = crate::crypto::derive_key_strong(password, &salt).unwrap();
            let nonce = crate::crypto::random_bytes(12);
            let encrypted_payload =
                crate::crypto::encrypt_aes_gcm(&key, &nonce, payload_text.as_bytes()).unwrap();
            serde_json::to_vec(&ExportFile {
                version: FILE_VERSION,
                salt,
                nonce,
                encrypted_payload,
                metadata: ExportMetadata {
                    export_date: "2026-12-12T00:00:00Z".into(),
                    aeroftp_version: "test".into(),
                    server_count: 1,
                    has_credentials: false,
                },
            })
            .unwrap()
        };
        // 1000 nested arrays: far past serde_json's recursion limit of 128,
        // which materializing the value as `serde_json::Value` would hit.
        let deep = format!("{} {}", "[".repeat(1000), "]".repeat(1000));
        let deep_object = format!("{}1{}", r#"{"a":["#.repeat(200), "]}".repeat(200));
        // Numbers past `f64` in both directions, and every other kind of
        // JSON value, including a string that is not an answer.
        for unsupported in [
            deep.as_str(),
            deep_object.as_str(),
            "1e400",
            "-1e400",
            "1e-400",
            "123456789012345678901234567890",
            "0.5",
            "true",
            "null",
            r#"{"answer":"present"}"#,
            r#"["present"]"#,
            r#""elsewhere""#,
        ] {
            let (servers, _, _) =
                import_profiles_from_bytes(&file_with_raw_answer(unsupported), password)
                    .unwrap_or_else(|e| {
                        panic!(
                            "an unsupported dav answer must not fail the import: {}: {e}",
                            &unsupported[..unsupported.len().min(20)]
                        )
                    });
            assert_eq!(servers.len(), 1);
            assert_eq!(servers[0].id, "srv_dav", "the profile is processed");
            assert!(
                servers[0].jianguoyun_dav_folder.is_none(),
                "an unsupported value is no answer: {:?}",
                servers[0].jianguoyun_dav_folder
            );
        }
        // The two real answers still read from the same encrypted format.
        for answer in ["present", "absent"] {
            let quoted = format!("\"{answer}\"");
            let (servers, _, _) =
                import_profiles_from_bytes(&file_with_raw_answer(&quoted), password)
                    .expect("the import must not fail on a real answer");
            assert_eq!(servers[0].jianguoyun_dav_folder.as_deref(), Some(answer));
        }
    }

    /// Issue #214: an export bundle carries `provider_secrets` keyed by
    /// profile id; the round-trip must surface them intact so the destination
    /// device can write the OAuth / Jotta blobs back into the per-profile
    /// vault keys without re-parsing.
    #[test]
    fn round_trip_preserves_provider_secrets() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_secrets_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let server_a = sample_server("server-a", "googledrive");
        let server_b = sample_server("server-b", "jottacloud");

        let mut secrets = HashMap::new();
        secrets.insert(
            "server-a".to_string(),
            ProviderSecrets {
                oauth: Some(
                    r#"{"access_token":"AT","refresh_token":"RT","expires_at":null,"token_type":"Bearer","scopes":[]}"#
                        .to_string(),
                ),
                jotta_refresh: None,
                // BYO OAuth app credentials must survive the round-trip so an
                // imported OAuth profile reconnects without re-entering them.
                oauth_client_id: Some("client-id-abc".to_string()),
                oauth_client_secret: Some("client-secret-xyz".to_string()),
                ..Default::default()
            },
        );
        secrets.insert(
            "server-b".to_string(),
            ProviderSecrets {
                oauth: None,
                jotta_refresh: Some(
                    r#"{"refresh_token":"jotta-rt","token_endpoint":"https://example/token","username":"alice"}"#
                        .to_string(),
                ),
                ..Default::default()
            },
        );

        let metadata = export_profiles(
            vec![server_a, server_b],
            secrets.clone(),
            "pw-12345678",
            &tmp,
        )
        .expect("export should succeed");
        assert!(
            metadata.has_credentials,
            "metadata.has_credentials must include provider tokens"
        );

        let (servers, restored_secrets, _meta) =
            import_profiles(&tmp, "pw-12345678").expect("import should succeed");
        assert_eq!(servers.len(), 2);
        assert_eq!(restored_secrets.len(), 2);
        assert_eq!(
            restored_secrets
                .get("server-a")
                .and_then(|s| s.oauth.clone()),
            secrets.get("server-a").and_then(|s| s.oauth.clone())
        );
        assert_eq!(
            restored_secrets
                .get("server-a")
                .and_then(|s| s.oauth_client_id.clone()),
            Some("client-id-abc".to_string()),
            "BYO OAuth client_id must survive export -> import"
        );
        assert_eq!(
            restored_secrets
                .get("server-a")
                .and_then(|s| s.oauth_client_secret.clone()),
            Some("client-secret-xyz".to_string()),
            "BYO OAuth client_secret must survive export -> import"
        );
        assert_eq!(
            restored_secrets
                .get("server-b")
                .and_then(|s| s.jotta_refresh.clone()),
            secrets
                .get("server-b")
                .and_then(|s| s.jotta_refresh.clone())
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// CWP-20B: a Crypt profile (either overlay kind) must re-import AS a Crypt
    /// profile. The `aeroCryptOverlay` binding (kind + remoteScope) and the
    /// overlay password/salt secrets must survive the export -> import round-trip;
    /// before the fix the binding lived in a frontend-only field that
    /// `ServerProfileExport` silently dropped, so the import degraded to plaintext.
    #[test]
    fn round_trip_preserves_crypt_overlay_binding_both_kinds() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_crypt_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        // Native AeroCrypt on a subfolder scope.
        let mut native = sample_server("crypt-native", "filen");
        native.aero_crypt_overlay = Some(serde_json::json!({
            "enabled": true,
            "kind": "aerocrypt",
            "remoteScope": "/AeroCryptTest",
        }));
        native.has_stored_aero_crypt_password = Some(true);

        // Interop rclone-crypt with a second password (salt).
        let mut rclone = sample_server("crypt-rclone", "sftp");
        rclone.aero_crypt_overlay = Some(serde_json::json!({
            "enabled": true,
            "kind": "rclone-crypt",
            "remoteScope": "/enc",
            "directoryNameEncryption": true,
        }));
        rclone.has_stored_aero_crypt_password = Some(true);
        rclone.has_stored_aero_crypt_salt = Some(true);

        let mut secrets = HashMap::new();
        secrets.insert(
            "crypt-native".to_string(),
            ProviderSecrets {
                aerocrypt_overlay_pw: Some("native-overlay-pw".to_string()),
                aerocrypt_overlay_keyfile_path: Some("/home/user/.aeroftp/vault.key".to_string()),
                ..Default::default()
            },
        );
        secrets.insert(
            "crypt-rclone".to_string(),
            ProviderSecrets {
                aerocrypt_overlay_pw: Some("rclone-pw1".to_string()),
                aerocrypt_overlay_salt: Some("rclone-pw2-salt".to_string()),
                ..Default::default()
            },
        );

        export_profiles(vec![native, rclone], secrets.clone(), "pw-12345678", &tmp)
            .expect("export should succeed");

        let (servers, restored_secrets, _meta) =
            import_profiles(&tmp, "pw-12345678").expect("import should succeed");

        let native_out = servers.iter().find(|s| s.id == "crypt-native").unwrap();
        assert_eq!(
            native_out
                .aero_crypt_overlay
                .as_ref()
                .and_then(|b| b.get("kind"))
                .and_then(|k| k.as_str()),
            Some("aerocrypt"),
            "native crypt binding kind must survive"
        );
        assert_eq!(
            native_out
                .aero_crypt_overlay
                .as_ref()
                .and_then(|b| b.get("remoteScope"))
                .and_then(|s| s.as_str()),
            Some("/AeroCryptTest"),
            "native crypt remoteScope must survive"
        );

        let rclone_out = servers.iter().find(|s| s.id == "crypt-rclone").unwrap();
        assert_eq!(
            rclone_out
                .aero_crypt_overlay
                .as_ref()
                .and_then(|b| b.get("kind"))
                .and_then(|k| k.as_str()),
            Some("rclone-crypt"),
            "rclone-crypt binding kind must survive"
        );

        assert_eq!(
            restored_secrets
                .get("crypt-native")
                .and_then(|s| s.aerocrypt_overlay_pw.clone()),
            Some("native-overlay-pw".to_string()),
        );
        // The AeroCrypt keyfile PATH round-trips (the keyfile contents never do).
        assert_eq!(
            restored_secrets
                .get("crypt-native")
                .and_then(|s| s.aerocrypt_overlay_keyfile_path.clone()),
            Some("/home/user/.aeroftp/vault.key".to_string()),
        );
        assert_eq!(
            restored_secrets
                .get("crypt-rclone")
                .and_then(|s| s.aerocrypt_overlay_salt.clone()),
            Some("rclone-pw2-salt".to_string()),
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// v4.1.4 export audit: four persistent fields that live at the TOP LEVEL of
    /// `ServerProfile` (outside the opaque `options` blob) were silently dropped
    /// by the `.aeroftp` profile export because `ServerProfileExport` had no slot
    /// for them: `publicUrlBase` (share links), `customIconUrl`/`faviconUrl`
    /// (icons), `skipDeltaEligibilityPrompt` (silenced classic-fallback modal),
    /// plus the per-profile Filen CLI API key secret (`filen_api_key_<id>`, kept
    /// only in the vault). All must survive export -> import.
    #[test]
    fn round_trip_preserves_top_level_profile_fields_and_filen_api_key() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_toplevel_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let mut server = sample_server("filen-profile", "filen");
        server.public_url_base = Some("https://share.example.com/".to_string());
        server.custom_icon_url = Some("data:image/png;base64,CUSTOMICON".to_string());
        server.favicon_url = Some("data:image/png;base64,FAVICON".to_string());
        server.skip_delta_eligibility_prompt = Some(true);

        let mut secrets = HashMap::new();
        secrets.insert(
            "filen-profile".to_string(),
            ProviderSecrets {
                filen_api_key: Some("filen-cli-api-key-secret".to_string()),
                aws_session_token: Some("aws-sts-token-secret".to_string()),
                onedrive_drive_id: Some("b!driveid123".to_string()),
                onedrive_drive_type: Some("business".to_string()),
                proton_native_session: Some(
                    r#"{"uid":"u","access_token":"a","key_password":"k"}"#.to_string(),
                ),
                ..Default::default()
            },
        );

        export_profiles(vec![server], secrets, "pw-12345678", &tmp).expect("export should succeed");

        let (servers, restored_secrets, _meta) =
            import_profiles(&tmp, "pw-12345678").expect("import should succeed");

        let out = servers.iter().find(|s| s.id == "filen-profile").unwrap();
        assert_eq!(
            out.public_url_base.as_deref(),
            Some("https://share.example.com/"),
            "publicUrlBase must survive (share links)"
        );
        assert_eq!(
            out.custom_icon_url.as_deref(),
            Some("data:image/png;base64,CUSTOMICON"),
            "customIconUrl must survive"
        );
        assert_eq!(
            out.favicon_url.as_deref(),
            Some("data:image/png;base64,FAVICON"),
            "faviconUrl must survive"
        );
        assert_eq!(
            out.skip_delta_eligibility_prompt,
            Some(true),
            "skipDeltaEligibilityPrompt must survive"
        );
        assert_eq!(
            restored_secrets
                .get("filen-profile")
                .and_then(|s| s.filen_api_key.clone()),
            Some("filen-cli-api-key-secret".to_string()),
            "Filen CLI API key must survive as a provider secret"
        );
        assert_eq!(
            restored_secrets
                .get("filen-profile")
                .and_then(|s| s.aws_session_token.clone()),
            Some("aws-sts-token-secret".to_string()),
            "AWS STS session token must survive as a provider secret"
        );
        assert_eq!(
            restored_secrets
                .get("filen-profile")
                .and_then(|s| s.onedrive_drive_id.clone()),
            Some("b!driveid123".to_string()),
            "OneDrive drive id must survive"
        );
        assert_eq!(
            restored_secrets
                .get("filen-profile")
                .and_then(|s| s.onedrive_drive_type.clone()),
            Some("business".to_string()),
            "OneDrive drive type must survive"
        );
        assert_eq!(
            restored_secrets
                .get("filen-profile")
                .and_then(|s| s.proton_native_session.clone()),
            Some(r#"{"uid":"u","access_token":"a","key_password":"k"}"#.to_string()),
            "the native Proton Drive session must survive"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// Issue #215 Caveat A: a multi-protocol profile that opted into
    /// `persistModeCredentials` must re-import with that opt-in intact AND with
    /// its per-mode credential snapshots (`server_modes_<id>`) restored, so the
    /// user keeps each protocol's saved credentials on a fresh device. The same
    /// round-trip also exercises the OAuth Remote Path field (`initial_path`)
    /// the harmonized OAuth pages added: verify it survives export -> import too.
    #[test]
    fn round_trip_preserves_mode_credentials_and_oauth_remote_path() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_modecreds_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        // A Koofr profile saved in two protocol modes, with the per-protocol
        // "remember credentials" opt-in ON and an OAuth Remote Path set.
        let mut server = sample_server("koofr-multi", "koofr");
        server.persist_mode_credentials = Some(true);
        server.initial_path = Some("/Backups/AeroFTP".to_string());

        // The vault blob modeCredentialStore persists under `server_modes_<id>`:
        // one entry per protocol mode, single-use secrets already stripped.
        let modes_json = r#"{"koofr":{"username":"u@example.com","password":"native-pw","server":"app.koofr.net"},"webdav":{"username":"u@example.com","password":"dav-pw","server":"app.koofr.net/dav/Koofr"}}"#;

        let mut secrets = HashMap::new();
        secrets.insert(
            "koofr-multi".to_string(),
            ProviderSecrets {
                mode_credentials: Some(modes_json.to_string()),
                ..Default::default()
            },
        );

        let metadata = export_profiles(vec![server], secrets.clone(), "pw-12345678", &tmp)
            .expect("export should succeed");
        assert!(
            metadata.has_credentials,
            "a profile carrying only per-protocol snapshots must still flip has_credentials"
        );

        let (servers, restored_secrets, _meta) =
            import_profiles(&tmp, "pw-12345678").expect("import should succeed");
        assert_eq!(servers.len(), 1);

        let out = &servers[0];
        assert_eq!(
            out.persist_mode_credentials,
            Some(true),
            "the persistModeCredentials opt-in must survive the round-trip"
        );
        assert_eq!(
            out.initial_path.as_deref(),
            Some("/Backups/AeroFTP"),
            "the OAuth Remote Path (initial_path) must survive the round-trip"
        );
        assert_eq!(
            restored_secrets
                .get("koofr-multi")
                .and_then(|s| s.mode_credentials.clone()),
            Some(modes_json.to_string()),
            "each protocol mode's saved credentials must survive the round-trip"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// Issue #214: existing `.aeroftp` files (file version 1, exported before
    /// the refactor) do not carry the `provider_secrets` section. Importing
    /// them must succeed, returning an empty map instead of erroring on the
    /// missing field.
    #[test]
    fn import_legacy_v1_without_provider_secrets() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_legacy_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let server = sample_server("server-a", "ftp");
        export_profiles(vec![server], HashMap::new(), "pw-12345678", &tmp)
            .expect("export should succeed");

        let (servers, secrets, _meta) =
            import_profiles(&tmp, "pw-12345678").expect("legacy import should succeed");
        assert_eq!(servers.len(), 1);
        assert!(
            secrets.is_empty(),
            "files exported without provider_secrets must yield an empty map"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// v4.1.4 pre-tag audit: legacy/provider-backed profiles can be hostless,
    /// so one missing `host` or `username` field must not sink the whole import.
    #[test]
    fn legacy_hostless_profile_defaults_host_and_username() {
        let payload = serde_json::json!({
            "servers": [{
                "id": "legacy-drive",
                "name": "Legacy Drive",
                "port": 0,
                "protocol": "googledrive"
            }]
        });
        let decoded: ExportPayload =
            serde_json::from_value(payload).expect("hostless payload should deserialize");
        assert_eq!(decoded.servers.len(), 1);
        assert_eq!(decoded.servers[0].host, "");
        assert_eq!(decoded.servers[0].username, "");

        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_hostless_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let metadata = export_profiles(decoded.servers, HashMap::new(), "pw-12345678", &tmp)
            .expect("export metadata should tolerate hostless profile");
        assert_eq!(metadata.server_count, 1);

        let (servers, _secrets, _meta) =
            import_profiles(&tmp, "pw-12345678").expect("hostless import should round-trip");
        assert_eq!(servers[0].host, "");
        assert_eq!(servers[0].username, "");

        let _ = std::fs::remove_file(&tmp);
    }

    /// Empty `ProviderSecrets` entries should not flip `has_credentials` on
    /// when no actual password or token is present, so the import dialog
    /// keeps showing the unobtrusive "no credentials" path.
    #[test]
    fn empty_provider_secrets_do_not_force_has_credentials() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_empty_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let server = sample_server("server-a", "ftp");
        let metadata = export_profiles(vec![server], HashMap::new(), "pw-12345678", &tmp).unwrap();
        assert!(!metadata.has_credentials);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn strip_options_borne_secrets_removes_totp_and_passphrase() {
        let mut options = Some(serde_json::json!({
            "totp_secret": "JBSWY3DPEHPK3PXP",
            "key_passphrase": "hunter2",
            "remotePath": "/data",
            "sasToken": "sv=2020&sig=abc",
        }));
        strip_options_borne_secrets(&mut options);
        let map = options.as_ref().unwrap().as_object().unwrap();
        assert!(!map.contains_key("totp_secret"));
        assert!(!map.contains_key("key_passphrase"));
        assert!(!map.contains_key("sasToken"));
        assert_eq!(
            map.get("remotePath").and_then(|v| v.as_str()),
            Some("/data")
        );
    }

    #[test]
    fn options_totp_secret_flips_has_credentials() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_totp_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mut server = sample_server("server-a", "filen");
        server.options = Some(serde_json::json!({ "totp_secret": "JBSWY3DPEHPK3PXP" }));
        let metadata = export_profiles(vec![server], HashMap::new(), "pw-12345678", &tmp).unwrap();
        assert!(
            metadata.has_credentials,
            "a TOTP seed in options is a credential"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn oauth_client_secret_alone_flips_has_credentials() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp_export_oauth_secret_{}_{}.aeroftp",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let server = sample_server("server-a", "googledrive");
        let mut secrets = HashMap::new();
        secrets.insert(
            "server-a".to_string(),
            ProviderSecrets {
                oauth_client_secret: Some("client-secret-only".to_string()),
                ..Default::default()
            },
        );
        let metadata = export_profiles(vec![server], secrets, "pw-12345678", &tmp).unwrap();
        assert!(
            metadata.has_credentials,
            "a BYO OAuth client_secret alone is a credential"
        );
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod cleartext_consent_tests {
    use super::*;

    #[test]
    fn only_cleartext_off_this_machine_needs_consent() {
        assert!(endpoint_needs_cleartext_consent(Some(
            "http://minio.example.com:9000"
        )));
        // On a LAN, and on an mDNS name, the bytes are on a wire other machines
        // share: still consent.
        assert!(endpoint_needs_cleartext_consent(Some(
            "http://192.168.1.10:9000"
        )));
        assert!(endpoint_needs_cleartext_consent(Some(
            "http://minio.local:9000"
        )));

        assert!(!endpoint_needs_cleartext_consent(Some(
            "http://127.0.0.1:9000"
        )));
        assert!(!endpoint_needs_cleartext_consent(Some(
            "http://localhost:9000"
        )));
        assert!(!endpoint_needs_cleartext_consent(Some(
            "https://s3.example.com"
        )));
        assert!(!endpoint_needs_cleartext_consent(None));
        assert!(!endpoint_needs_cleartext_consent(Some("   ")));
    }

    #[test]
    fn the_import_listing_marks_the_profile_that_would_need_it() {
        let with_cleartext = ServerProfileExport {
            options: Some(serde_json::json!({ "endpoint": "http://minio.example.com:9000" })),
            ..sample()
        };
        let over_tls = ServerProfileExport {
            options: Some(serde_json::json!({ "endpoint": "https://s3.example.com" })),
            ..sample()
        };
        let no_endpoint = ServerProfileExport {
            options: None,
            ..sample()
        };
        assert_eq!(
            with_cleartext.cleartext_endpoint_note(),
            " [cleartext endpoint]"
        );
        assert_eq!(over_tls.cleartext_endpoint_note(), "");
        assert_eq!(no_endpoint.cleartext_endpoint_note(), "");
        // Swift sends the password to its host, or to a full URL saved as the
        // endpoint when the host names no scheme.
        let swift = |host: &str, options: serde_json::Value| {
            ServerProfileExport {
                protocol: Some("swift".to_string()),
                host: host.to_string(),
                options: Some(options),
                ..sample()
            }
            .cleartext_endpoint_note()
        };
        let marked = " [cleartext endpoint]";
        let endpoint = serde_json::json!({ "endpoint": "http://k.example.com:5000" });
        assert_eq!(swift("http://k.example.com", serde_json::json!({})), marked);
        assert_eq!(swift("k.example.com", endpoint.clone()), marked);
        assert_eq!(swift("https://k.example.com", endpoint), "");
        assert_eq!(swift("http://127.0.0.1:5000", serde_json::json!({})), "");
    }

    fn sample() -> ServerProfileExport {
        serde_json::from_value(serde_json::json!({
            "id": "srv_1",
            "name": "s",
            "host": "h",
            "port": 443,
            "username": "u",
            "protocol": "s3",
            "initialPath": null,
            "localInitialPath": null,
            "color": null,
            "lastConnected": null,
            "options": null,
            "providerId": "minio",
            "credential": null,
            "hasStoredCredential": null
        }))
        .expect("sample profile")
    }
}

/// SECVAL-A (v4.2.0 pre-release validation, lead 6): a credentials-off
/// `.aeroftp` export goes through the production core
/// (`export_server_profiles_core`, include_credentials=false), is decrypted
/// back with `import_profiles`, and the surviving `options` keys are checked.
/// `totp_secret` is the control (it is on the strip list, so its absence proves
/// the strip ran); `peerTicket` is the AeroShare DocTicket that the friend
/// profile carries (`upsertFriendProfile` in src/utils/aeroShare.ts).
#[cfg(test)]
mod secval_a_tests {
    use super::*;

    #[tokio::test]
    async fn secval_a_credentials_off_export_does_not_carry_peer_ticket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("friends.aeroftp");
        let servers = serde_json::json!([{
            "id": "peer_AFIDDUMMY",
            "name": "friend",
            "host": "AFIDDUMMY",
            "port": 0,
            "username": "friend",
            "protocol": "peer",
            "initialPath": null,
            "localInitialPath": null,
            "color": null,
            "lastConnected": null,
            "providerId": null,
            "credential": null,
            "hasStoredCredential": null,
            "options": {
                "peerNamespace": "dummy-namespace-id",
                "peerTicket": "docaaadummyticketnotarealdocticket",
                "peerLocalFolder": "/tmp/dummy-replica",
                "peerRole": "replicator",
                "totp_secret": "JBSWY3DPEHPK3PXP"
            }
        }]);
        let meta = crate::export_server_profiles_core(
            servers.to_string(),
            "pw-12345678".to_string(),
            false,
            path.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("credentials-off export");
        let (out, secrets, _meta) = import_profiles(&path, "pw-12345678").expect("import");
        let opts = out[0]
            .options
            .as_ref()
            .and_then(|o| o.as_object())
            .cloned()
            .unwrap_or_default();
        let keys: Vec<&String> = opts.keys().collect();
        eprintln!(
            "SECVAL-A lead 6: has_credentials={} provider_secrets={} surviving option keys={keys:?} peerTicket={:?}",
            meta.has_credentials,
            secrets.len(),
            opts.get("peerTicket")
        );
        assert!(
            !opts.contains_key("totp_secret"),
            "control: the strip list must have run"
        );
        assert!(
            !meta.has_credentials,
            "the file is labelled credential-free"
        );
        assert!(
            !opts.contains_key("peerTicket"),
            "a credentials-off export still carries the AeroShare peerTicket: {:?}",
            opts.get("peerTicket")
        );
    }

    /// A Telnyx profile can hold its API key as the user name: an export
    /// without credentials carries the key's label.
    #[tokio::test]
    async fn a_credentials_off_export_does_not_carry_a_telnyx_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telnyx.aeroftp");
        let servers = serde_json::json!([{
            "id": "t", "name": "telnyx", "host": "", "port": 443,
            "username": "KEY123", "protocol": "s3", "providerId": "custom-s3",
            "options": {"endpoint": "https://us-central-1.telnyxcloudstorage.com"}
        }]);
        crate::export_server_profiles_core(
            servers.to_string(),
            "pw-12345678".to_string(),
            false,
            path.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect("credentials-off export");
        let (out, _, meta) = import_profiles(&path, "pw-12345678").expect("import");
        assert!(!meta.has_credentials);
        assert_eq!(
            out[0].username,
            crate::bridge_shared::telnyx_profile_label("KEY123")
        );
    }
}
