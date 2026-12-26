//! OAuth2 Authentication Module
//!
//! Provides OAuth2 authentication flow for cloud providers like Google Drive,
//! Dropbox, and OneDrive. Uses system browser for authorization and keyring
//! for secure token storage.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use oauth2::{
    basic::BasicClient, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EndpointNotSet, EndpointSet, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, RefreshToken,
    Scope, TokenResponse, TokenUrl,
};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// In-memory token cache for when vault is locked (master mode).
/// Tokens survive the session but are NOT persisted to disk.
static MEMORY_TOKEN_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static MEMORY_TOKEN_REVISIONS: [std::sync::atomic::AtomicU64; 8] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 8];

fn legacy_revision(provider: OAuthProvider) -> &'static std::sync::atomic::AtomicU64 {
    let index = match provider {
        OAuthProvider::Google => 0,
        OAuthProvider::GooglePhotos => 1,
        OAuthProvider::Dropbox => 2,
        OAuthProvider::OneDrive => 3,
        OAuthProvider::Box => 4,
        OAuthProvider::PCloud => 5,
        OAuthProvider::ZohoWorkdrive => 6,
        OAuthProvider::YandexDisk => 7,
    };
    &MEMORY_TOKEN_REVISIONS[index]
}

/// The number of each insertion of a record into the memory cache. A record
/// read, adopted and then restored with the same contents (a legacy file the
/// locked vault's migration keeps) is a second insertion with its own number:
/// the contents alone cannot tell the two apart.
static MEMORY_RECORD_INCARNATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn incarnation_key(key: &str) -> String {
    format!("\0incarnation:{key}")
}

/// Insert `json` at `key` as a new incarnation of that record.
fn insert_memory_record(map: &mut HashMap<String, String>, key: &str, json: String) {
    let incarnation = MEMORY_RECORD_INCARNATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    map.insert(incarnation_key(key), incarnation.to_string());
    map.insert(key.to_owned(), json);
}

/// The incarnation of the record at `key`; 0 for one inserted without a number.
fn memory_incarnation(map: &HashMap<String, String>, key: &str) -> u64 {
    map.get(&incarnation_key(key))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// Where an adoption moved incarnation `incarnation` of the singleton record
/// from `key`. Two adoptions of the same singleton (one record, then another
/// restored by a migration, with the same contents or not) each keep their own
/// destination, and the marker holds no token.
fn adopted_destination_key(key: &str, incarnation: u64) -> String {
    format!("{}{incarnation}", adopted_marker_prefix(key))
}

fn adopted_marker_prefix(key: &str) -> String {
    format!("\0adopted:{key}\0")
}

fn invalidate_memory_tokens(
    cache: &mut Option<HashMap<String, String>>,
    revision: &std::sync::atomic::AtomicU64,
    account: &str,
) {
    revision.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(map) = cache.as_mut() {
        map.remove(account);
        map.remove(&incarnation_key(account));
        let from_account = adopted_marker_prefix(account);
        map.retain(|key, val| {
            !key.starts_with(&from_account) && !(key.starts_with("\0adopted:") && val == account)
        });
    }
}

/// The memory fallback of a token read: the profile's own record, else (for a
/// profile read) the legacy singleton, which is moved to the profile key as the
/// vault's lazy migration moves it, once `valid` accepts it. The profile's
/// sign-out then removes the only copy, so no later read restores it.
fn adopt_memory_record(
    map: &mut HashMap<String, String>,
    account: &str,
    legacy: &str,
    adopt_legacy: bool,
    valid: impl FnOnce(&str) -> Result<(), ProviderError>,
) -> Result<Option<Zeroizing<String>>, ProviderError> {
    if let Some(json) = map.get(account) {
        return Ok(Some(Zeroizing::new(json.clone())));
    }
    if !adopt_legacy || account == legacy {
        return Ok(None);
    }
    let Some(json) = map.get(legacy) else {
        return Ok(None);
    };
    valid(json)?;
    let incarnation = memory_incarnation(map, legacy);
    let json = map.remove(legacy).expect("the singleton read above");
    map.remove(&incarnation_key(legacy));
    let adopted = Zeroizing::new(json.clone());
    map.insert(
        adopted_destination_key(legacy, incarnation),
        account.to_owned(),
    );
    insert_memory_record(map, account, json);
    Ok(Some(adopted))
}

/// Replace the memory record a refresh read (`observed`, incarnation
/// `incarnation` of `key`) with the refreshed `json`, only while it is
/// unchanged. A profile read that adopted the singleton during the refresh
/// moved it verbatim ([`adopt_memory_record`]): the refreshed tokens go where
/// that incarnation moved, so a provider that retires the previous refresh
/// token leaves no profile holding it. Any other change keeps the record and
/// refuses the refresh.
fn replace_memory_record(
    map: &mut HashMap<String, String>,
    key: &str,
    incarnation: u64,
    observed: &str,
    json: &str,
) -> bool {
    let at = if map.get(key).is_some_and(|raw| raw == observed)
        && memory_incarnation(map, key) == incarnation
    {
        Some(key.to_owned())
    } else {
        map.get(&adopted_destination_key(key, incarnation))
            .filter(|moved| map.get(moved.as_str()).is_some_and(|raw| raw == observed))
            .cloned()
    };
    let Some(at) = at else {
        return false;
    };
    map.insert(at, json.to_owned());
    true
}

/// Configured OAuth2 client with auth and token endpoints set (v5 typestates)
type ConfiguredClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

/// Simple error wrapper for the oauth2 HTTP client adapter.
#[derive(Debug)]
struct OAuth2TransportError(String);

impl std::fmt::Display for OAuth2TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for OAuth2TransportError {}

/// reqwest's `Display` for a timeout is the generic "error sending request",
/// so a token request that ran out of time says so.
fn token_transport_error(
    e: reqwest::Error,
    limit: std::time::Duration,
) -> oauth2::HttpClientError<OAuth2TransportError> {
    if e.is_timeout() {
        oauth2::HttpClientError::Other(format!(
            "the token server did not answer within {} s",
            limit.as_secs()
        ))
    } else {
        oauth2::HttpClientError::Other(e.to_string())
    }
}

/// Async HTTP client adapter for oauth2 v5.
/// Bridges the project's reqwest (0.13) with oauth2's `AsyncHttpClient` trait.
/// Required because oauth2 v5's built-in reqwest support targets reqwest 0.12.
struct OAuth2HttpClient;

impl<'c> oauth2::AsyncHttpClient<'c> for OAuth2HttpClient {
    type Error = oauth2::HttpClientError<OAuth2TransportError>;
    type Future = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<oauth2::HttpResponse, Self::Error>>
                + Send
                + Sync
                + 'c,
        >,
    >;

    /// Send one token request, connect and whole reply bounded by the
    /// sign-in limit.
    fn call(&'c self, request: oauth2::HttpRequest) -> Self::Future {
        Box::pin(async move {
            let limit = super::http_limits::limit(super::http_limits::SIGN_IN_TIMEOUT);
            let client = reqwest::Client::builder()
                .user_agent(crate::providers::AEROFTP_USER_AGENT)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(limit)
                .timeout(limit)
                .build()
                .map_err(|e| oauth2::HttpClientError::Other(e.to_string()))?;

            let method = reqwest::Method::from_bytes(request.method().as_str().as_bytes())
                .unwrap_or(reqwest::Method::POST);
            let url = request.uri().to_string();

            let mut builder = client.request(method, &url);
            for (name, value) in request.headers() {
                builder = builder.header(name.as_str(), value.as_bytes());
            }
            builder = builder.body(request.into_body());

            let response = builder
                .send()
                .await
                .map_err(|e| token_transport_error(e, limit))?;

            let status_code = response.status().as_u16();
            let headers = response.headers().clone();
            let body = response
                .bytes()
                .await
                .map_err(|e| token_transport_error(e, limit))?;

            let mut http_response = http::Response::builder().status(
                http::StatusCode::from_u16(status_code)
                    .unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR),
            );
            for (name, value) in headers.iter() {
                http_response = http_response.header(name.as_str(), value.as_bytes());
            }
            http_response
                .body(body.to_vec())
                .map_err(|e| oauth2::HttpClientError::Other(e.to_string()))
        })
    }
}
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

use super::ProviderError;

/// OAuth2 provider types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OAuthProvider {
    Google,
    GooglePhotos,
    Dropbox,
    OneDrive,
    Box,
    PCloud,
    ZohoWorkdrive,
    YandexDisk,
}

impl std::fmt::Display for OAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthProvider::Google => write!(f, "Google Drive"),
            OAuthProvider::GooglePhotos => write!(f, "Google Photos"),
            OAuthProvider::Dropbox => write!(f, "Dropbox"),
            OAuthProvider::OneDrive => write!(f, "OneDrive"),
            OAuthProvider::YandexDisk => write!(f, "Yandex Disk"),
            OAuthProvider::Box => write!(f, "Box"),
            OAuthProvider::PCloud => write!(f, "pCloud"),
            OAuthProvider::ZohoWorkdrive => write!(f, "Zoho WorkDrive"),
        }
    }
}

/// OAuth2 configuration for a provider
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthConfig {
    pub provider: OAuthProvider,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub auth_url: String,
    pub token_url: String,
    pub scopes: Vec<String>,
    pub redirect_uri: String,
    /// Extra query parameters for the authorization URL (e.g., token_access_type=offline for Dropbox)
    pub extra_auth_params: Vec<(String, String)>,
    /// Server profile identifier that owns these tokens. When non-empty the
    /// vault stores tokens under `oauth_<provider>_<profile_id>`, enabling two
    /// distinct profiles for the same provider (work + personal Google Drive)
    /// to coexist on the same device. When empty the vault falls back to the
    /// legacy singleton key `oauth_<provider>`, which preserves the historic
    /// behaviour for callers that have not yet been wired through. A read with
    /// a non-empty profile_id that misses the per-profile key migrates the
    /// legacy entry under the new key on the first hit. Issue #214.
    profile_id: String,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            provider: OAuthProvider::Google,
            client_id: String::new(),
            client_secret: None,
            auth_url: String::new(),
            token_url: String::new(),
            scopes: Vec::new(),
            redirect_uri: String::new(),
            extra_auth_params: Vec::new(),
            profile_id: String::new(),
        }
    }
}

impl OAuthConfig {
    /// Bind this configuration to a server profile so the vault layer stores
    /// the resulting tokens under `oauth_<provider>_<profile_id>` instead of
    /// the legacy singleton `oauth_<provider>` key. Issue #214.
    pub fn with_profile_id(mut self, profile_id: &str) -> Self {
        self.profile_id = profile_id.to_string();
        self
    }

    /// Server profile identifier bound to this configuration. Empty when the
    /// caller has not bound a profile yet, in which case the vault falls back
    /// to the legacy per-provider key.
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    /// Create Google Drive OAuth config with dynamic callback port
    pub fn google_with_port(client_id: &str, client_secret: &str, port: u16) -> Self {
        Self {
            provider: OAuthProvider::Google,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            scopes: vec![
                "https://www.googleapis.com/auth/drive".to_string(),
                "https://www.googleapis.com/auth/drive.file".to_string(),
            ],
            redirect_uri: format!("http://127.0.0.1:{}/callback", port),
            // prompt=consent forces Google to re-issue a refresh token on
            // every authorization. Without it Google returns a refresh
            // token only on the first consent: a re-auth after the token
            // expires then yields an access-token-only response, and the
            // profile breaks again as soon as that access token lapses.
            // See issue #196.
            extra_auth_params: vec![
                ("access_type".to_string(), "offline".to_string()),
                ("prompt".to_string(), "consent".to_string()),
            ],
            profile_id: String::new(),
        }
    }

    /// Create Google Drive OAuth config (default port for token refresh only)
    pub fn google(client_id: &str, client_secret: &str) -> Self {
        Self::google_with_port(client_id, client_secret, 0)
    }

    /// Create Google Photos OAuth config with dynamic callback port
    pub fn google_photos_with_port(client_id: &str, client_secret: &str, port: u16) -> Self {
        Self {
            provider: OAuthProvider::GooglePhotos,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            scopes: vec![
                "https://www.googleapis.com/auth/photoslibrary.readonly".to_string(),
                "https://www.googleapis.com/auth/photoslibrary.appendonly".to_string(),
                "https://www.googleapis.com/auth/userinfo.email".to_string(),
                "https://www.googleapis.com/auth/userinfo.profile".to_string(),
            ],
            redirect_uri: format!("http://127.0.0.1:{}/callback", port),
            // Same Google quirk as Drive: prompt=consent guarantees a
            // refresh token on every re-authorization. See issue #196.
            extra_auth_params: vec![
                ("access_type".to_string(), "offline".to_string()),
                ("prompt".to_string(), "consent".to_string()),
            ],
            profile_id: String::new(),
        }
    }

    /// Create Google Photos OAuth config (default port for token refresh only)
    pub fn google_photos(client_id: &str, client_secret: &str) -> Self {
        Self::google_photos_with_port(client_id, client_secret, 0)
    }

    /// Create Dropbox OAuth config with dynamic callback port
    pub fn dropbox_with_port(client_id: &str, client_secret: &str, port: u16) -> Self {
        Self {
            provider: OAuthProvider::Dropbox,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://www.dropbox.com/oauth2/authorize".to_string(),
            token_url: "https://api.dropboxapi.com/oauth2/token".to_string(),
            scopes: vec![
                "account_info.read".to_string(),
                "files.metadata.read".to_string(),
                "files.metadata.write".to_string(),
                "files.content.read".to_string(),
                "files.content.write".to_string(),
                "files.permanent_delete".to_string(),
                "sharing.read".to_string(),
                "sharing.write".to_string(),
            ],
            redirect_uri: format!("http://127.0.0.1:{}/callback", port),
            extra_auth_params: vec![("token_access_type".to_string(), "offline".to_string())],
            profile_id: String::new(),
        }
    }

    /// Create Dropbox OAuth config (default port for token refresh only)
    pub fn dropbox(client_id: &str, client_secret: &str) -> Self {
        Self::dropbox_with_port(client_id, client_secret, 0)
    }

    /// Create OneDrive OAuth config with dynamic callback port
    /// Microsoft Entra ID requires http://localhost (not 127.0.0.1) for redirect URIs
    pub fn onedrive_with_port(client_id: &str, client_secret: &str, port: u16) -> Self {
        Self {
            provider: OAuthProvider::OneDrive,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".to_string(),
            token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token".to_string(),
            scopes: vec![
                "Files.ReadWrite".to_string(),
                "Files.ReadWrite.All".to_string(),
                "offline_access".to_string(),
            ],
            redirect_uri: format!("http://localhost:{}/callback", port),
            extra_auth_params: vec![],
            profile_id: String::new(),
        }
    }

    /// Create OneDrive OAuth config (default port for token refresh only)
    pub fn onedrive(client_id: &str, client_secret: &str) -> Self {
        Self::onedrive_with_port(client_id, client_secret, 0)
    }

    /// Create Box OAuth config with dynamic callback port
    pub fn box_cloud_with_port(client_id: &str, client_secret: &str, port: u16) -> Self {
        Self {
            provider: OAuthProvider::Box,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://account.box.com/api/oauth2/authorize".to_string(),
            token_url: "https://api.box.com/oauth2/token".to_string(),
            scopes: vec![],
            redirect_uri: format!("http://127.0.0.1:{}/callback", port),
            extra_auth_params: vec![],
            profile_id: String::new(),
        }
    }

    /// Create Box OAuth config (default port for token refresh only)
    pub fn box_cloud(client_id: &str, client_secret: &str) -> Self {
        Self::box_cloud_with_port(client_id, client_secret, 0)
    }

    /// Create pCloud OAuth config with dynamic callback port and region
    pub fn pcloud_with_port(client_id: &str, client_secret: &str, port: u16, region: &str) -> Self {
        // GAP-A06: pCloud EU uses eapi.pcloud.com for API/token endpoint
        let token_url = if region == "eu" {
            "https://eapi.pcloud.com/oauth2_token"
        } else {
            "https://api.pcloud.com/oauth2_token"
        };
        Self {
            provider: OAuthProvider::PCloud,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://my.pcloud.com/oauth2/authorize".to_string(),
            token_url: token_url.to_string(),
            scopes: vec![],
            redirect_uri: format!("http://localhost:{}/callback", port),
            extra_auth_params: vec![],
            profile_id: String::new(),
        }
    }

    /// The region whose host issues the tokens of this configuration, for a
    /// provider whose tokens only work there (see `TokenRecord::region`).
    pub(crate) fn token_region(&self) -> Option<&'static str> {
        (self.provider == OAuthProvider::PCloud).then(|| {
            if self.token_url.contains("eapi.pcloud.com") {
                "eu"
            } else {
                "us"
            }
        })
    }

    /// Create pCloud OAuth config (default port for token refresh only)
    pub fn pcloud(client_id: &str, client_secret: &str, region: &str) -> Self {
        Self::pcloud_with_port(client_id, client_secret, 0, region)
    }

    /// Get Zoho OAuth domain for a given region
    fn zoho_domain(region: &str) -> &'static str {
        match region {
            "eu" => "accounts.zoho.eu",
            "in" => "accounts.zoho.in",
            "au" => "accounts.zoho.com.au",
            "jp" => "accounts.zoho.jp",
            "uk" => "accounts.zoho.uk",
            "ca" => "accounts.zohocloud.ca",
            "sa" => "accounts.zoho.sa",
            "cn" => "accounts.zoho.com.cn",
            "ae" => "accounts.zoho.ae",
            _ => "accounts.zoho.com", // US default
        }
    }

    /// Create Zoho WorkDrive OAuth config with dynamic callback port and region
    pub fn zoho_with_port(client_id: &str, client_secret: &str, port: u16, region: &str) -> Self {
        let domain = Self::zoho_domain(region);
        Self {
            provider: OAuthProvider::ZohoWorkdrive,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: format!("https://{}/oauth/v2/auth", domain),
            token_url: format!("https://{}/oauth/v2/token", domain),
            scopes: vec![
                "WorkDrive.files.ALL".to_string(),
                "WorkDrive.team.ALL".to_string(),
                "WorkDrive.workspace.ALL".to_string(),
                "WorkDrive.teamfolders.ALL".to_string(),
                "WorkDrive.links.ALL".to_string(),
                "WorkDrive.labels.ALL".to_string(),
                "ZohoFiles.files.ALL".to_string(),
            ],
            redirect_uri: format!("http://127.0.0.1:{}/callback", port),
            extra_auth_params: vec![
                ("access_type".to_string(), "offline".to_string()),
                ("prompt".to_string(), "consent".to_string()),
            ],
            profile_id: String::new(),
        }
    }

    /// Create Zoho WorkDrive OAuth config (default port for token refresh only)
    pub fn zoho(client_id: &str, client_secret: &str, region: &str) -> Self {
        Self::zoho_with_port(client_id, client_secret, 0, region)
    }

    /// Create Yandex Disk OAuth config with dynamic callback port
    pub fn yandex_disk_with_port(client_id: &str, client_secret: &str, port: u16) -> Self {
        Self {
            provider: OAuthProvider::YandexDisk,
            client_id: client_id.to_string(),
            client_secret: Some(client_secret.to_string()),
            auth_url: "https://oauth.yandex.com/authorize".to_string(),
            token_url: "https://oauth.yandex.com/token".to_string(),
            scopes: vec![
                "cloud_api:disk.read".to_string(),
                "cloud_api:disk.write".to_string(),
                "cloud_api:disk.info".to_string(),
                "cloud_api:disk.app_folder".to_string(),
            ],
            redirect_uri: format!("http://localhost:{}/callback", port),
            extra_auth_params: vec![],
            profile_id: String::new(),
        }
    }

    /// Create Yandex Disk OAuth config (default port for token refresh only)
    pub fn yandex_disk(client_id: &str, client_secret: &str) -> Self {
        Self::yandex_disk_with_port(client_id, client_secret, 0)
    }
}

/// Stored OAuth2 tokens: zeroized on drop (VER-007)
#[derive(Debug, Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>, // Unix timestamp
    pub token_type: String,
    pub scopes: Vec<String>,
}

/// Provenance stays inside the encrypted record. A new authorization mints a
/// family; refresh preserves it. Old clients dropping it fail closed in a bound
/// connection instead of silently substituting a different login.
#[derive(Serialize, Deserialize)]
struct TokenRecord {
    #[serde(flatten)]
    tokens: StoredTokens,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_family: Option<String>,
    /// The public client id of the OAuth app that authorized these tokens,
    /// recorded at authorization and kept by every refresh. A bearer token
    /// keeps working after the app is changed in Settings, so the app that
    /// decides what the token sees (an "app folder" app sees its own root)
    /// is the one recorded here, not the one configured now. Absent on a
    /// record written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    /// The region whose host issued these tokens, for a provider whose tokens
    /// only work there (pCloud, `us` or `eu`), kept by every rewrite of the
    /// record. It travels with the token, so two profiles signed in to
    /// accounts in different regions each keep their own host. Absent on a
    /// record written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    region: Option<String>,
    #[serde(skip)]
    source: TokenSource,
    #[serde(skip)]
    credential_owner: Option<i64>,
    #[serde(skip)]
    raw: Zeroizing<String>,
}

#[derive(Default)]
enum TokenSource {
    #[default]
    Unavailable,
    Partition(i64),
    Vault,
    /// The key and the incarnation the read found there.
    Memory(String, u64),
}

impl TokenRecord {
    fn family(&self) -> Result<String, ProviderError> {
        if let Some(family) = &self.owner_family {
            return Ok(family.clone());
        }
        // Compatibility for a record written before families were present.
        // The identifier is keyed even inside the encrypted record. A memory
        // token has a process key and can only ever receive an epoch journal.
        static MEMORY_KEY: std::sync::OnceLock<Zeroizing<[u8; 32]>> = std::sync::OnceLock::new();
        let key = match crate::credential_store::CredentialStore::from_cache() {
            Some(store) => Zeroizing::new(store.derive_user_partition_wrapping_key()),
            None => MEMORY_KEY
                .get_or_init(|| {
                    let bytes = crate::crypto::random_bytes(32);
                    let mut key = [0; 32];
                    key.copy_from_slice(&bytes);
                    Zeroizing::new(key)
                })
                .clone(),
        };
        let key = crate::user_crypto::secret_key_from_bytes(&key);
        let material = Zeroizing::new(
            serde_json::to_string(&(&self.tokens.access_token, &self.tokens.refresh_token))
                .map_err(|_| token_owner_changed())?,
        );
        crate::user_crypto::metadata_tag(&key, b"oauth-legacy-owner-family-v2", &material)
            .map(|tag| format!("legacy-v2:{tag}"))
            .map_err(|_| token_owner_changed())
    }
}

/// The region recorded in a stored token's JSON (see `TokenRecord::region`).
pub(crate) fn token_json_region(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    recorded_region(value.get("region")?.as_str()?)
}

fn recorded_region(region: &str) -> Option<String> {
    let region = region.trim();
    (!region.is_empty()).then(|| region.to_owned())
}

/// A stored token's JSON with `region` recorded in it, for a token that comes
/// from elsewhere (an import) together with the host that issued it. One that
/// names its region already, or that is no JSON object, is returned as it is.
pub(crate) fn token_json_with_region(json: &str, region: &str) -> String {
    let Some(region) = recorded_region(region).filter(|_| token_json_region(json).is_none()) else {
        return json.to_owned();
    };
    let Ok(serde_json::Value::Object(mut record)) = serde_json::from_str(json) else {
        return json.to_owned();
    };
    record.insert("region".into(), region.into());
    serde_json::to_string_pretty(&record).unwrap_or_else(|_| json.to_owned())
}

struct TokenOwner {
    user: Option<i64>,
    family: String,
}

fn token_owner_changed() -> ProviderError {
    ProviderError::TargetChanged
}

/// The vault read of a token key through the partition's block record: a
/// private token a failed foreign sweep could not remove reads as absent
/// here too, so its plaintext never reaches a connection.
fn vault_token_read(
    store: &crate::credential_store::CredentialStore,
    key: &str,
) -> Result<Option<Zeroizing<String>>, String> {
    crate::user_partitions::vault_secret_blocked_read(key, &|k| match store.get_secret(k) {
        Ok(value) => Ok(Some(value)),
        Err(crate::credential_store::CredentialError::NotFound(_)) => Ok(None),
        Err(error) => Err(error.to_string()),
    })
}

/// What a refresh reports when its write found the vault closed (locked
/// since the refresh read the token): not a change of the token's owner.
const REFRESH_VAULT_CLOSED: &str =
    "Credential vault is not open; the refreshed authorization was not saved";

/// A refused write of a refreshed record as the caller sees it: the vault
/// closed meanwhile ([`crate::user_partitions::VAULT_NOT_OPEN`]) as itself,
/// anything else as a token whose owner changed.
fn refresh_write_refused(error: String) -> ProviderError {
    if error == crate::user_partitions::VAULT_NOT_OPEN {
        ProviderError::Other(REFRESH_VAULT_CLOSED.to_string())
    } else {
        token_owner_changed()
    }
}

/// Where the record a pending rotation replaces was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingSource {
    /// The row of this account.
    Partition(i64),
    /// The vault key, read by the legacy owner or before any account.
    Vault,
}

/// A refreshed record its refresh could not write, with the record it
/// replaces as the refresh read it ([`PENDING_ROTATIONS`]).
#[derive(Clone)]
struct PendingRotation {
    source: PendingSource,
    read: Zeroizing<String>,
    record: Zeroizing<String>,
}

/// Refreshed records not written, by `(credential owner, vault key)`. The
/// provider issued them in exchange for the refresh token the record read
/// holds, and a provider that retires a refresh token once it is used (Box,
/// Microsoft) leaves the refreshed one the only live chain: a write refused
/// for anything but a change of the record (its row withheld until the
/// account's alignment, the vault locked meanwhile, the active account
/// switched) keeps it here, zeroized on drop. Before the next exchange for
/// that key and owner the kept record is written over what the refresh read
/// and used ([`OAuth2Manager::settle_pending_rotation`]); while its row is
/// still withheld there is no exchange at all; once the record changed it is
/// dropped, as it is by a new sign-in or a sign-out of the key. Kept for this
/// process, as Jottacloud keeps its pending rotations.
static PENDING_ROTATIONS: std::sync::LazyLock<std::sync::Mutex<PendingRotations>> =
    std::sync::LazyLock::new(Default::default);

/// The rotation kept for each `(credential owner, vault key)`.
type PendingRotations = HashMap<(Option<i64>, String), PendingRotation>;

fn pending_rotations() -> std::sync::MutexGuard<'static, PendingRotations> {
    PENDING_ROTATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keep `rotation` for `account` of `owner`, refused for `why`.
fn file_pending_rotation(owner: Option<i64>, account: &str, rotation: PendingRotation, why: &str) {
    log::warn!(
        "OAuth: the refreshed authorization of {account} was not saved ({why}); it is kept for the write before the next refresh"
    );
    pending_rotations().insert((owner, account.to_owned()), rotation);
}

/// Drop the rotation kept for `account` of `owner`: any (`None`), or only
/// while it is still `settled`, so one filed since stays.
fn drop_pending_rotation(owner: Option<i64>, account: &str, settled: Option<&PendingRotation>) {
    let mut pending = pending_rotations();
    let key = (owner, account.to_owned());
    if pending.get(&key).is_some_and(|kept| {
        settled.is_none_or(|settled| kept.record.as_str() == settled.record.as_str())
    }) {
        pending.remove(&key);
    }
}

/// Drop the rotation kept for `account` of `owner` only while it was filed
/// for `read`, the record a sign-out just removed: a successor filed for a
/// credential stored after the removal is another chain's and stays. A kept
/// rotation whose `read` matches nothing deleted settles to `Changed` on the
/// next exchange, so keeping one is never a resurrection.
fn drop_pending_rotation_for_record(owner: Option<i64>, account: &str, read: &str) {
    let mut pending = pending_rotations();
    let key = (owner, account.to_owned());
    if pending
        .get(&key)
        .is_some_and(|kept| kept.read.as_str() == read)
    {
        pending.remove(&key);
    }
}

/// The refreshed record kept for `account` of `owner` (test only).
#[cfg(test)]
fn pending_rotation_record(owner: Option<i64>, account: &str) -> Option<String> {
    pending_rotations()
        .get(&(owner, account.to_owned()))
        .map(|kept| kept.record.to_string())
}

/// Own one legacy pathname before reading it. Failure restores without
/// overwriting a newly created original. A conflicting recovery copy remains
/// owner-only rather than deleting an authorization that was not migrated.
struct ClaimedTokenFile {
    original: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl ClaimedTokenFile {
    // Called only while LegacyTokenGuard excludes every cooperating migrator
    // and sign-out. A crash releases that lock but does not run Drop.
    fn recovery_paths(
        original: &std::path::Path,
    ) -> Result<Vec<std::path::PathBuf>, ProviderError> {
        let parent = original.parent().ok_or_else(token_owner_changed)?;
        let stem = original
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(token_owner_changed)?;
        let prefix = format!("{stem}.migration-");
        let mut claims = Vec::new();
        for entry in std::fs::read_dir(parent).map_err(|_| token_owner_changed())? {
            let entry = entry.map_err(|_| token_owner_changed())?;
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
                continue;
            };
            if uuid::Uuid::parse_str(suffix).is_err() {
                continue;
            }
            if !entry
                .file_type()
                .map_err(|_| token_owner_changed())?
                .is_file()
            {
                return Err(token_owner_changed());
            }
            claims.push(entry.path());
        }
        Ok(claims)
    }

    fn recover(original: &std::path::Path) -> Result<(), ProviderError> {
        let claims = Self::recovery_paths(original)?;
        if !original.exists() {
            // Never select arbitrarily between different stranded logins.
            if claims.len() > 1 {
                return Err(token_owner_changed());
            }
            if let Some(path) = claims.first() {
                std::fs::hard_link(path, original).map_err(|_| token_owner_changed())?;
            }
        }
        // A recreated original is the newer authorization; old claims must
        // never resurrect after a later migration or sign-out. Unlink only:
        // a crash during recovery can leave two names for the same inode.
        for path in claims {
            std::fs::remove_file(path).map_err(|_| token_owner_changed())?;
        }
        Ok(())
    }

    fn claim(original: &std::path::Path) -> Result<Self, ProviderError> {
        let path = original.with_extension(format!("migration-{}", uuid::Uuid::new_v4()));
        std::fs::rename(original, &path)
            .map_err(|_| ProviderError::AuthenticationFailed("No stored authorization".into()))?;
        let claimed = Self {
            original: original.to_owned(),
            path,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&claimed.path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| {
                    ProviderError::Other("Could not protect legacy authorization".into())
                })?;
        }
        Ok(claimed)
    }

    fn discard(self) -> Result<(), ProviderError> {
        std::fs::remove_file(&self.path)
            .map_err(|_| ProviderError::Other("Could not remove migrated authorization".into()))
    }
}

impl Drop for ClaimedTokenFile {
    fn drop(&mut self) {
        if !self.path.exists() {
            return;
        }
        // hard_link creates only an absent destination, unlike rename on Unix.
        // Keep the protected recovery file when an original was recreated.
        if std::fs::hard_link(&self.path, &self.original).is_ok() {
            let _ = std::fs::remove_file(&self.path);
        } else {
            warn!("Legacy authorization retained in a protected migration recovery file");
        }
    }
}

/// Permanent lock inode shared by legacy migration and sign-out in every
/// desktop/CLI/MCP process. Never unlink it: a replacement inode would allow
/// two independent owners. The OS releases the advisory lock after a crash.
struct LegacyTokenGuard(Option<std::fs::File>);

#[cfg(all(test, unix))]
thread_local! {
    /// Test seam: the sign-out lock on this thread answers ENOLCK, so a test
    /// can drive the whole `delete_tokens` path, vault included, into it.
    static FORCE_SIGNOUT_ENOLCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A sign-out step's name and the closure a test runs there.
#[cfg(test)]
type SignoutStepHook = Option<(&'static str, Box<dyn FnOnce()>)>;

#[cfg(test)]
thread_local! {
    /// Test seam: a closure run once at the named step of a sign-out on this
    /// thread ("resolved": its account is resolved; "lock-wait": it waits
    /// for the sign-out lock), so a test can switch the account there.
    static SIGNOUT_STEP_HOOK: std::cell::RefCell<SignoutStepHook> =
        const { std::cell::RefCell::new(None) };
}

/// Run `hook` once when a sign-out on this thread reaches `step` (tests only).
#[cfg(test)]
pub(crate) fn on_signout_step_for_test(step: &'static str, hook: impl FnOnce() + 'static) {
    SIGNOUT_STEP_HOOK.with(|slot| *slot.borrow_mut() = Some((step, Box::new(hook))));
}

#[cfg(test)]
thread_local! {
    /// Test seam: a closure run once between a failed adoption swap and the
    /// winner re-read, so a test can remove the profile's row in between.
    static BEFORE_ADOPTION_WINNER_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Arm [`BEFORE_ADOPTION_WINNER_READ`] on this thread (tests only).
#[cfg(test)]
pub(crate) fn before_adoption_winner_read_for_test(hook: impl FnOnce() + 'static) {
    BEFORE_ADOPTION_WINNER_READ.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn adoption_winner_read_hook() {
    BEFORE_ADOPTION_WINNER_READ.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

fn signout_step(_step: &'static str) {
    #[cfg(test)]
    {
        let hook = SIGNOUT_STEP_HOOK.with(|slot| {
            let mut slot = slot.borrow_mut();
            match slot.as_ref() {
                Some((step, _)) if *step == _step => slot.take().map(|(_, hook)| hook),
                _ => None,
            }
        });
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// Make the sign-out lock on this thread answer ENOLCK (tests only).
#[cfg(all(test, unix))]
pub(crate) fn force_signout_enolck_for_test(on: bool) {
    FORCE_SIGNOUT_ENOLCK.with(|force| force.set(on));
}

/// Seed the in-memory token cache for one account (tests only).
// Only the unix-gated block of `profile_auth_tests` uses it (Windows CI
// denies an unused function).
#[cfg(all(test, unix))]
pub(crate) fn seed_memory_token_for_test(account: &str, json: &str) {
    let mut cache = MEMORY_TOKEN_CACHE.lock().unwrap();
    insert_memory_record(
        cache.get_or_insert_with(HashMap::new),
        account,
        json.to_owned(),
    );
}

/// Whether the in-memory token cache still holds one account (tests only).
// Only the unix-gated block of `profile_auth_tests` uses it (Windows CI
// denies an unused function).
#[cfg(all(test, unix))]
pub(crate) fn memory_token_cache_contains_for_test(account: &str) -> bool {
    MEMORY_TOKEN_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|map| map.contains_key(account))
}

/// Why the caller wants the legacy lock. Only the lock-error policy differs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LegacyLockUse {
    Migration,
    Signout,
}

/// What a failed lock attempt proves about other lock holders.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LegacyLockFailure {
    /// The filesystem has no file locks, so no process can hold this one.
    NoLocks,
    /// ENOLCK: the kernel may only be out of lock records while another
    /// process still holds the lock.
    Unproven,
    Other,
}

fn legacy_lock_failure(error: &std::io::Error) -> LegacyLockFailure {
    if error.kind() == std::io::ErrorKind::Unsupported {
        LegacyLockFailure::NoLocks
    } else if crate::user_partitions::file_locks_unavailable(error) {
        LegacyLockFailure::Unproven
    } else {
        LegacyLockFailure::Other
    }
}

impl LegacyTokenGuard {
    fn acquire(legacy_path: &std::path::Path) -> Result<Self, ProviderError> {
        let guard = Self::lock(legacy_path, LegacyLockUse::Migration)?;
        if guard.0.is_some() {
            ClaimedTokenFile::recover(legacy_path)?;
        }
        Ok(guard)
    }

    fn acquire_for_signout(legacy_path: &std::path::Path) -> Result<Self, ProviderError> {
        Self::lock(legacy_path, LegacyLockUse::Signout)
    }

    fn lock(legacy_path: &std::path::Path, use_: LegacyLockUse) -> Result<Self, ProviderError> {
        #[cfg(all(test, unix))]
        if use_ == LegacyLockUse::Signout && FORCE_SIGNOUT_ENOLCK.with(std::cell::Cell::get) {
            return Self::lock_with(legacy_path, use_, |_| {
                Err(std::fs::TryLockError::Error(
                    std::io::Error::from_raw_os_error(libc::ENOLCK),
                ))
            });
        }
        Self::lock_with(legacy_path, use_, |file| file.try_lock())
    }

    /// `try_lock` is a parameter so a test can play a lock error that the
    /// operating system cannot be made to return on demand.
    fn lock_with(
        legacy_path: &std::path::Path,
        use_: LegacyLockUse,
        mut try_lock: impl FnMut(&std::fs::File) -> Result<(), std::fs::TryLockError>,
    ) -> Result<Self, ProviderError> {
        let path = legacy_path.with_extension("migration.lock");
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(|e| {
            ProviderError::Other(format!(
                "Legacy authorization lock unavailable: {}",
                e.kind()
            ))
        })?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match try_lock(&file) {
                Ok(()) => {
                    return Ok(Self(Some(file)));
                }
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    if use_ == LegacyLockUse::Signout {
                        signout_step("lock-wait");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25))
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(ProviderError::Other(
                        "Legacy authorization is busy; try again".into(),
                    ))
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    let unlocked = match (legacy_lock_failure(&error), use_) {
                        // A filesystem without locks: no process can hold this
                        // lock, and `with_legacy_claim_guard` refuses to migrate
                        // with an unlocked guard, so no migrator can exist for a
                        // sign-out to race with.
                        (LegacyLockFailure::NoLocks, _) => true,
                        // An unlocked guard only disables migration.
                        (LegacyLockFailure::Unproven, LegacyLockUse::Migration) => true,
                        // ENOLCK says this process got no lock record, not that
                        // nobody holds the lock. What is on disk proves nothing
                        // either: a migrator's recovery moves its claim back to
                        // the legacy name between any two looks. Sign-out waits
                        // for a lock it can prove.
                        (LegacyLockFailure::Unproven, LegacyLockUse::Signout) => {
                            return Err(ProviderError::Other(
                                "Legacy authorization lock unavailable (no lock record left); nothing was signed out, try again".into(),
                            ))
                        }
                        (LegacyLockFailure::Other, _) => false,
                    };
                    if unlocked {
                        return Ok(Self(None));
                    }
                    return Err(ProviderError::Other(format!(
                        "Legacy authorization lock unavailable: {}",
                        error.kind()
                    )));
                }
            }
        }
    }
}

impl Drop for LegacyTokenGuard {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

// All callers use file -> cache -> vault order. The callback owns the claim,
// so its returns/errors finalize it before either guard is released.
fn with_legacy_token_claim<T>(
    cache: &Mutex<Option<HashMap<String, String>>>,
    path: &std::path::Path,
    migrate: impl FnOnce(
        &mut Option<HashMap<String, String>>,
        ClaimedTokenFile,
    ) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    let process = LegacyTokenGuard::acquire(path)?;
    with_legacy_claim_guard(cache, path, process, migrate)
}

fn with_legacy_claim_guard<T>(
    cache: &Mutex<Option<HashMap<String, String>>>,
    path: &std::path::Path,
    process: LegacyTokenGuard,
    migrate: impl FnOnce(
        &mut Option<HashMap<String, String>>,
        ClaimedTokenFile,
    ) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    if process.0.is_none() {
        return Err(ProviderError::AuthenticationFailed(
            "Legacy authorization cannot be migrated on a filesystem without locks; sign in again"
                .into(),
        ));
    }
    let mut cache = cache.lock().map_err(|_| token_owner_changed())?;
    let claimed = ClaimedTokenFile::claim(path)?;
    migrate(&mut cache, claimed)
}

// A token miss with no legacy file and no claim is answered before any lock:
// with nothing to migrate there is nothing to coordinate.
fn with_stored_legacy_token_claim<T>(
    cache: &Mutex<Option<HashMap<String, String>>>,
    path: &std::path::Path,
    migrate: impl FnOnce(
        &mut Option<HashMap<String, String>>,
        ClaimedTokenFile,
    ) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    if !path.exists() && ClaimedTokenFile::recovery_paths(path)?.is_empty() {
        return Err(ProviderError::AuthenticationFailed(
            "No stored authorization".into(),
        ));
    }
    with_legacy_token_claim(cache, path, migrate)
}

// Sign-out purges every valid stranded claim without selecting a login to
// restore. Keep the same file -> cache -> vault order as migration.
#[cfg(test)]
fn with_legacy_signout<T>(
    cache: &Mutex<Option<HashMap<String, String>>>,
    path: &std::path::Path,
    clear: impl FnOnce(&mut Option<HashMap<String, String>>) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    let process = LegacyTokenGuard::acquire_for_signout(path)?;
    with_legacy_signout_guard(cache, path, process, clear)
}

// Only the unix tests can play ENOLCK, so this shares their cfg.
#[cfg(all(test, unix))]
fn with_legacy_signout_with<T>(
    cache: &Mutex<Option<HashMap<String, String>>>,
    path: &std::path::Path,
    try_lock: impl FnMut(&std::fs::File) -> Result<(), std::fs::TryLockError>,
    clear: impl FnOnce(&mut Option<HashMap<String, String>>) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    let process = LegacyTokenGuard::lock_with(path, LegacyLockUse::Signout, try_lock)?;
    with_legacy_signout_guard(cache, path, process, clear)
}

fn with_legacy_signout_guard<T>(
    cache: &Mutex<Option<HashMap<String, String>>>,
    path: &std::path::Path,
    _process: LegacyTokenGuard,
    clear: impl FnOnce(&mut Option<HashMap<String, String>>) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    let mut cache = cache.lock().map_err(|_| token_owner_changed())?;
    for claim in ClaimedTokenFile::recovery_paths(path)? {
        // A claim holds the plaintext legacy authorization, so overwrite it
        // before the unlink. A crash during recovery can leave the claim and
        // the legacy file as two names of one inode: the overwrite then
        // reaches that file too, which this sign-out is removing anyway.
        crate::credential_store::secure_delete(&claim).map_err(|_| {
            ProviderError::Other("Could not remove legacy authorization recovery file".into())
        })?;
    }
    clear(&mut cache)
}

impl StoredTokens {
    /// Check if token is expired (with 5 min buffer)
    pub fn is_expired(&self) -> bool {
        if let Some(expires_at) = self.expires_at {
            let now = chrono::Utc::now().timestamp();
            expires_at <= now + 300 // 5 minutes buffer
        } else {
            false // No expiry = assume valid
        }
    }
}

/// Cross-process advisory lease guarding the OAuth refresh + persist
/// critical section.
///
/// The in-process `refresh_guard` mutex only serializes refreshes inside ONE
/// process. The desktop app and the long-running MCP server are SEPARATE
/// processes sharing the same vault. Without cross-process coordination both
/// can refresh the same provider concurrently and, for providers that rotate
/// the refresh token on every refresh (Box, Dropbox, Google), invalidate
/// each other's token: the exact F5 failure mode (MCP serving a stale /
/// dead token after a GUI re-auth). This lease makes the refresh
/// single-owner across processes; the loser waits a bounded time then
/// re-reads the token the winner just persisted (hot-reload) instead of
/// racing the rotation.
///
/// Implemented with an atomic `create_new` lock file: portable (O_EXCL on
/// Unix, CREATE_NEW on Windows), no extra crate. A stale lease (holder
/// crashed without cleanup) is stolen after `STALE_SECS`, and acquisition
/// is bounded by `MAX_WAIT_MS`, so OAuth can never wedge permanently.
///
/// The native Proton Drive client takes the same lease for its rotating
/// session (`proton_native::vault`), keyed on its own vault key.
pub(crate) struct RefreshLease {
    path: std::path::PathBuf,
}

impl RefreshLease {
    const STALE_SECS: u64 = 30;
    const MAX_WAIT_MS: u64 = 10_000;
    const POLL_MS: u64 = 150;

    /// Try to become the single cross-process owner of the refresh for
    /// `slug`. `Ok(Some(lease))` => WE own it, perform the refresh.
    /// `Ok(None)` => another owner held it past the wait; the caller must
    /// re-load tokens (the other owner is refreshing) rather than refresh in
    /// parallel. `Err` => the lease storage itself failed, which no wait cures.
    pub(crate) async fn acquire_checked(slug: &str) -> Result<Option<Self>, ProviderError> {
        let dir = OAuth2Manager::token_dir().map_err(|_| {
            ProviderError::Other("Authorization refresh lease directory is unavailable".into())
        })?;
        Self::acquire_in(&dir, slug).await
    }

    async fn acquire_in(dir: &std::path::Path, slug: &str) -> Result<Option<Self>, ProviderError> {
        // A profile id can carry a path separator (an imported remote name).
        // Only the lock file name is made safe; token keys are unchanged. Two
        // ids that share a safe name only serialize their refreshes.
        let safe_slug: String = slug
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = dir.join(format!("refresh-{}.lock", safe_slug));
        let started = std::time::Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    let _ = writeln!(
                        f,
                        "{} {}",
                        std::process::id(),
                        chrono::Utc::now().timestamp()
                    );
                    return Ok(Some(Self { path }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Steal a stale lease (previous holder crashed).
                    if let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) {
                        if modified
                            .elapsed()
                            .map(|d| d.as_secs() >= Self::STALE_SECS)
                            .unwrap_or(true)
                        {
                            match std::fs::remove_file(&path) {
                                Ok(()) => continue,
                                // Another waiter stole it first.
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                                // A stale lease that cannot be removed would
                                // otherwise be retried here without a bound.
                                Err(e) => {
                                    return Err(ProviderError::Other(format!(
                                        "Authorization refresh lease storage unavailable: {}",
                                        e.kind()
                                    )))
                                }
                            }
                        }
                    }
                    if started.elapsed().as_millis() as u64 >= Self::MAX_WAIT_MS {
                        return Ok(None);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(Self::POLL_MS)).await;
                }
                Err(error) => {
                    return Err(ProviderError::Other(format!(
                        "Authorization refresh lease storage unavailable: {}",
                        error.kind()
                    )))
                }
            }
        }
    }
}

impl Drop for RefreshLease {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// OAuth2 Manager for handling authentication flows.
///
/// `Clone` is deliberate and cheap: it shares `pending_verifiers` and the
/// in-process `refresh_guard` so transfer workers for the same provider
/// instance cannot rotate refresh tokens concurrently (H-04 / DAG-P1-05B).
/// Cross-process serialization still goes through [`RefreshLease`].
pub struct OAuth2Manager {
    /// Pending PKCE verifiers for ongoing auth flows
    pending_verifiers: Arc<RwLock<HashMap<String, PkceCodeVerifier>>>,
    /// Callback server port (used in redirect URL generation)
    #[allow(dead_code)]
    callback_port: u16,
    credential_user: Option<i64>,
    /// Guard to prevent concurrent token refresh (H-04: avoids invalid_grant race).
    /// Shared across clones of the same manager so Dropbox/Box part workers
    /// serialize refresh against the primary.
    refresh_guard: Arc<tokio::sync::Mutex<()>>,
    /// Sealed on the first token used by connect, shared with transfer clones.
    /// Key by profile, not user: changing active user must not create a new seal.
    token_owners: Arc<Mutex<HashMap<String, TokenOwner>>>,
}

/// Secret PKCE material for an encrypted, profile-bound headless attempt.
/// Callers must never serialize this into an IPC or CLI response.
#[derive(Serialize, Deserialize)]
pub struct HeadlessOAuthFlow {
    pub config: OAuthConfig,
    pub state: String,
    verifier: String,
    pub expires_at: i64,
}

impl Clone for OAuth2Manager {
    fn clone(&self) -> Self {
        Self {
            pending_verifiers: Arc::clone(&self.pending_verifiers),
            callback_port: self.callback_port,
            credential_user: self.credential_user,
            refresh_guard: Arc::clone(&self.refresh_guard),
            token_owners: Arc::clone(&self.token_owners),
        }
    }
}

/// The refusal of a token write whose account could not be resolved.
fn token_owner_unresolved(error: String) -> ProviderError {
    ProviderError::Other(format!("Failed to resolve token owner: {error}"))
}

/// The slug of 4shared's OAuth1 token, whose runtime keeps the profile id of
/// its key as it is (`provider_commands::store_fourshared_tokens`).
const FOURSHARED_SLUG: &str = "fourshared";

/// Whether the token key of `slug` lowercases its profile id: every
/// [`OAuth2Manager`] provider does, 4shared does not. Two profile ids that
/// differ only in case then name one key ([`oauth_token_key`]).
pub fn oauth_token_key_folds_case(slug: &str) -> bool {
    !slug.eq_ignore_ascii_case(FOURSHARED_SLUG)
}

/// The vault key of the OAuth token of `slug` for `profile_id`, as the
/// runtime of the provider stores and loads it: `oauth_<slug>_<profile_id>`,
/// or the legacy singleton `oauth_<slug>` for an empty `profile_id`, with
/// the slug lowercased and the profile id lowercased too where the provider
/// folds case ([`oauth_token_key_folds_case`]: every [`OAuth2Manager`]
/// provider, not 4shared). Every place that names a profile's OAuth token
/// (the runtimes, the alignment, an export or an import, the readiness and
/// auth-state reads) composes it here, so one profile names one key
/// everywhere.
pub fn oauth_token_key(slug: &str, profile_id: &str) -> String {
    let slug = slug.to_lowercase();
    if profile_id.is_empty() {
        format!("oauth_{slug}")
    } else if oauth_token_key_folds_case(&slug) {
        format!("oauth_{slug}_{}", profile_id.to_lowercase())
    } else {
        format!("oauth_{slug}_{profile_id}")
    }
}

impl OAuth2Manager {
    /// Bind refresh reads and writes to the account that owns the profile.
    pub fn with_credential_user(mut self, user_id: Option<i64>) -> Self {
        self.credential_user = user_id;
        self
    }

    /// The account this manager is bound to, for tests that prove a caller
    /// bound it before a lookup.
    #[cfg(test)]
    pub(crate) fn bound_credential_user(&self) -> Option<i64> {
        self.credential_user
    }
    /// The account a new authorization is written for, read once: the bound
    /// account, else the one active now (`Ok(None)`: no account exists). The
    /// partition copy goes to the account the vault write was decided for,
    /// so a switch between the two cannot part them.
    fn token_write_user(&self) -> Result<Option<i64>, String> {
        match self.credential_user {
            Some(user) => Ok(Some(user)),
            None => crate::user_partitions::active_user_id_for_write(),
        }
    }

    /// The user whose tokens, bound to a profile or not, must stay in their own
    /// partition: anyone but the legacy owner. In the shared vault they would
    /// be readable through the legacy owner's fallback, for example when an
    /// imported profile keeps its id. `user` is [`Self::token_write_user`],
    /// already read: `None` only when no account exists.
    fn private_token_user(user: Option<i64>) -> Result<Option<i64>, ProviderError> {
        let Some(user) = user else {
            return Ok(None);
        };
        crate::user_partitions::private_token_user(Some(user), "oauth")
            .map_err(token_owner_unresolved)
    }

    fn mirror_tokens(
        store: &crate::credential_store::CredentialStore,
        user: Option<i64>,
        account: &str,
        json: &str,
    ) -> Result<(), ProviderError> {
        #[cfg(test)]
        tests::run_before_token_mirror();
        let mirrored = match user {
            Some(user) => crate::user_partitions::mirror_credential_for_user_typed(
                store, user, account, "oauth", json,
            ),
            None => Ok(()),
        };
        mirrored.map_err(|e| ProviderError::Other(format!("Failed to store tokens: {e}")))
    }

    /// The vault half of a new authorization, then its partition mirror
    /// (MUV-4, per-profile keys only; the legacy singleton stays vault-only):
    /// whole or not at all, so tokens reported as not stored are never left
    /// in the vault for a reader of it ([`crate::user_partitions::store_vault_then_mirror`]).
    fn store_vault_tokens(
        store: &crate::credential_store::CredentialStore,
        user: Option<i64>,
        account: &str,
        profile_id: &str,
        json: &str,
    ) -> Result<(), ProviderError> {
        if profile_id.is_empty() {
            let result = store
                .store(account, json)
                .map_err(|e| ProviderError::Other(format!("Failed to store tokens: {}", e)));
            if result.is_ok() && crate::user_partitions::vault_write_is_owner(user) {
                crate::user_partitions::unblock_vault_secret_after_store(store, account, json)
                    .map_err(ProviderError::Other)?;
            }
            return result;
        }
        let result = crate::user_partitions::store_vault_then_mirror(store, account, json, || {
            Self::mirror_tokens(store, user, account, json).map_err(|e| e.to_string())
        })
        .map_err(ProviderError::Other);
        if result.is_ok() && crate::user_partitions::vault_write_is_owner(user) {
            crate::user_partitions::unblock_vault_secret_after_store(store, account, json)
                .map_err(ProviderError::Other)?;
        }
        result
    }
    pub async fn begin_headless(
        &self,
        config: OAuthConfig,
    ) -> Result<(String, HeadlessOAuthFlow), ProviderError> {
        let (url, state) = self.start_auth_flow(&config).await?;
        let verifier = self
            .pending_verifiers
            .write()
            .await
            .remove(&state)
            .ok_or_else(|| ProviderError::Other("Missing PKCE verifier".into()))?;
        Ok((
            url,
            HeadlessOAuthFlow {
                config,
                state,
                verifier: verifier.secret().clone(),
                expires_at: chrono::Utc::now().timestamp() + 600,
            },
        ))
    }

    /// Exchange without persisting: the caller owns the explicit user/profile scope.
    pub async fn finish_headless(
        &self,
        pending: &HeadlessOAuthFlow,
        code: &str,
        state: &str,
    ) -> Result<StoredTokens, ProviderError> {
        if state != pending.state || pending.expires_at <= chrono::Utc::now().timestamp() {
            return Err(ProviderError::AuthenticationFailed(
                "Authorization state mismatched or expired; begin again".into(),
            ));
        }
        self.exchange_auth_code(
            &pending.config,
            code,
            PkceCodeVerifier::new(pending.verifier.clone()),
        )
        .await
    }

    pub fn new() -> Self {
        Self {
            pending_verifiers: Arc::new(RwLock::new(HashMap::new())),
            callback_port: 0, // Will be assigned dynamically by OS
            credential_user: None,
            refresh_guard: Arc::new(tokio::sync::Mutex::new(())),
            token_owners: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Test-only: expose the shared refresh guard Arc for pointer-equality
    /// checks across transfer-worker clones (DAG-P1-05B).
    #[cfg(test)]
    pub(crate) fn refresh_guard_for_test(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.refresh_guard)
    }

    /// Start OAuth2 authorization flow - returns URL to open in browser
    pub async fn start_auth_flow(
        &self,
        config: &OAuthConfig,
    ) -> Result<(String, String), ProviderError> {
        let client = self.create_client(config)?;

        // Generate PKCE challenge
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

        // Generate state token for CSRF protection
        let (auth_url, csrf_token) = {
            let mut auth_builder = client
                .authorize_url(CsrfToken::new_random)
                .set_pkce_challenge(pkce_challenge);

            // Add scopes
            for scope in &config.scopes {
                auth_builder = auth_builder.add_scope(Scope::new(scope.clone()));
            }

            // Add extra auth parameters (e.g., token_access_type=offline for Dropbox)
            for (key, value) in &config.extra_auth_params {
                auth_builder = auth_builder.add_extra_param(key, value);
            }

            auth_builder.url()
        };

        let state = csrf_token.secret().clone();

        // Store verifier for later
        {
            let mut verifiers = self.pending_verifiers.write().await;
            verifiers.insert(state.clone(), pkce_verifier);
        }

        info!("OAuth2 auth URL generated for {:?}", config.provider);

        Ok((auth_url.to_string(), state))
    }

    /// Complete OAuth2 flow with authorization code
    pub async fn complete_auth_flow(
        &self,
        config: &OAuthConfig,
        code: &str,
        state: &str,
    ) -> Result<StoredTokens, ProviderError> {
        // Get and remove pending verifier
        let verifier = {
            let mut verifiers = self.pending_verifiers.write().await;
            verifiers.remove(state).ok_or_else(|| {
                ProviderError::AuthenticationFailed(
                    "Invalid state token - authorization flow expired or invalid".to_string(),
                )
            })?
        };

        let tokens = self.exchange_auth_code(config, code, verifier).await?;
        self.store_authorization(
            config.provider,
            &config.profile_id,
            &tokens,
            Some(&config.client_id),
            config.token_region(),
        )?;
        Ok(tokens)
    }

    async fn exchange_auth_code(
        &self,
        config: &OAuthConfig,
        code: &str,
        verifier: PkceCodeVerifier,
    ) -> Result<StoredTokens, ProviderError> {
        let client = self.create_client(config)?;
        let token_result = client
            .exchange_code(AuthorizationCode::new(code.to_string()))
            .set_pkce_verifier(verifier)
            .request_async(&OAuth2HttpClient)
            .await
            .map_err(|e| {
                ProviderError::AuthenticationFailed(format!("Token exchange failed: {}", e))
            })?;

        let expires_at = token_result
            .expires_in()
            .map(|d| chrono::Utc::now().timestamp() + d.as_secs() as i64);

        let tokens = StoredTokens {
            access_token: token_result.access_token().secret().clone(),
            refresh_token: token_result.refresh_token().map(|t| t.secret().clone()),
            expires_at,
            token_type: "Bearer".to_string(),
            scopes: config.scopes.clone(),
        };

        info!("OAuth2 tokens obtained for {:?}", config.provider);

        Ok(tokens)
    }

    /// Refresh access token using refresh token
    pub async fn refresh_tokens(
        &self,
        config: &OAuthConfig,
        refresh_token: &str,
    ) -> Result<StoredTokens, ProviderError> {
        let account = Self::token_account_key(config.provider, &config.profile_id);
        let observed = self.load_token_record(config.provider, &config.profile_id)?;
        self.verify_token_owner(&account, &observed)?;
        use subtle::ConstantTimeEq;
        if !observed
            .tokens
            .refresh_token
            .as_ref()
            .is_some_and(|stored| bool::from(stored.as_bytes().ct_eq(refresh_token.as_bytes())))
        {
            return Err(token_owner_changed());
        }
        let client = self.create_client(config)?;

        let token_result = client
            .exchange_refresh_token(&RefreshToken::new(refresh_token.to_string()))
            .request_async(&OAuth2HttpClient)
            .await
            .map_err(|e| {
                ProviderError::AuthenticationFailed(format!("Token refresh failed: {}", e))
            })?;

        let expires_at = token_result
            .expires_in()
            .map(|d| chrono::Utc::now().timestamp() + d.as_secs() as i64);

        let tokens = StoredTokens {
            access_token: token_result.access_token().secret().clone(),
            refresh_token: token_result
                .refresh_token()
                .map(|t| t.secret().clone())
                .or_else(|| Some(refresh_token.to_string())), // Keep old refresh token if not returned
            expires_at,
            token_type: "Bearer".to_string(),
            scopes: config.scopes.clone(),
        };

        // Update keyring under the profile-bound key, off the async worker:
        // another process may be writing the vault at the same moment.
        crate::credential_store::off_async_worker(|| {
            self.persist_refreshed_record(&account, &observed, &tokens)
        })?;

        info!("OAuth2 tokens refreshed for {:?}", config.provider);

        Ok(tokens)
    }

    /// Get valid access token (refreshing if needed).
    ///
    /// Two layers of concurrency control:
    /// - `refresh_guard`: serializes refresh within THIS process (H-04).
    /// - `RefreshLease`: serializes refresh ACROSS processes (desktop app vs
    ///   long-running MCP server), so refresh-token rotation can't make them
    ///   invalidate each other (F5 #1). Double-checked: after winning the
    ///   lease we re-load, so if the other process already refreshed we use
    ///   its result instead of refreshing again.
    pub async fn get_valid_token(
        &self,
        config: &OAuthConfig,
    ) -> Result<SecretString, ProviderError> {
        let _guard = self.refresh_guard.lock().await;
        let account = Self::token_account_key(config.provider, &config.profile_id);
        // A rotation an earlier refresh could not write goes first: it holds
        // the live refresh token, which the saved record no longer does.
        crate::credential_store::off_async_worker(|| self.settle_pending_rotation(&account))?;
        let mut record = self.load_token_record(config.provider, &config.profile_id)?;
        self.verify_token_owner(&account, &record)?;
        let mut tokens = record.tokens.clone();

        if tokens.is_expired() {
            // Per-profile lease: two profiles pointing at distinct accounts of
            // the same provider must not block each other's refresh.
            let slug = Self::token_account_key(config.provider, &config.profile_id);
            // Bounded, self-healing cross-process lease. `None` => another
            // process is the refresh owner: fall through to
            // the re-load below and use whatever it persisted.
            let _lease = RefreshLease::acquire_checked(&slug).await?;
            // One filed meanwhile by another manager of this process.
            crate::credential_store::off_async_worker(|| self.settle_pending_rotation(&account))?;
            // Double-check: the lease winner (possibly the other process)
            // may have already rotated+persisted a fresh token.
            record = self.load_token_record(config.provider, &config.profile_id)?;
            self.verify_token_owner(&account, &record)?;
            tokens = record.tokens.clone();
            if tokens.is_expired() {
                if _lease.is_none() {
                    return Err(ProviderError::Other(
                        "Authorization refresh is busy; try again".into(),
                    ));
                }
                if let Some(ref refresh_token) = tokens.refresh_token {
                    tokens = self.refresh_tokens(config, refresh_token).await?;
                } else {
                    return Err(ProviderError::AuthenticationFailed(
                        "Token expired and no refresh token available".to_string(),
                    ));
                }
            }
            // _lease drops here, releasing the cross-process lock.
        }

        Ok(SecretString::from(tokens.access_token.clone()))
    }

    /// Get the token storage directory
    fn token_dir() -> Result<std::path::PathBuf, ProviderError> {
        let token_dir = crate::portable::aeroftp_data_root()
            .ok_or_else(|| ProviderError::Other("Could not find AeroFTP data root".to_string()))?
            .join("oauth_tokens");
        if !token_dir.exists() {
            std::fs::create_dir_all(&token_dir).map_err(|e| {
                ProviderError::Other(format!("Failed to create token directory: {}", e))
            })?;
        }
        Ok(token_dir)
    }

    /// Compose the per-profile vault key when `profile_id` is non-empty,
    /// falling back to the legacy singleton key otherwise. Issue #214.
    fn token_account_key(provider: OAuthProvider, profile_id: &str) -> String {
        oauth_token_key(&format!("{:?}", provider), profile_id)
    }

    /// Legacy singleton vault key, used as fallback by `load_tokens` and
    /// migrated lazily on first hit when the caller supplies a non-empty
    /// `profile_id`. Issue #214.
    fn legacy_token_account_key(provider: OAuthProvider) -> String {
        format!("oauth_{:?}", provider).to_lowercase()
    }

    /// Store tokens for the given provider/profile pair. With an empty
    /// `profile_id` this writes the legacy singleton key, preserving the
    /// historic behaviour for callers that have not yet been wired through.
    /// Issue #214.
    pub fn store_tokens(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
        tokens: &StoredTokens,
    ) -> Result<(), ProviderError> {
        self.store_tokens_with_client(provider, profile_id, tokens, None)
    }

    /// [`Self::store_tokens`] for a new authorization, recording the public
    /// client id of the app that obtained the tokens (see `TokenRecord`).
    pub fn store_tokens_with_client(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
        tokens: &StoredTokens,
        client_id: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.store_authorization(provider, profile_id, tokens, client_id, None)
    }

    /// [`Self::store_tokens_with_client`], recording also the region whose
    /// host issued the tokens (see `TokenRecord::region`).
    pub(crate) fn store_authorization(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
        tokens: &StoredTokens,
        client_id: Option<&str>,
        region: Option<&str>,
    ) -> Result<(), ProviderError> {
        let record = TokenRecord {
            tokens: tokens.clone(),
            owner_family: Some(format!("v1:{}", uuid::Uuid::new_v4())),
            client_id: client_id
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            region: region.and_then(recorded_region),
            source: TokenSource::Unavailable,
            credential_owner: self.credential_user,
            raw: Zeroizing::new(String::new()),
        };
        let json = Zeroizing::new(
            serde_json::to_string_pretty(&record)
                .map_err(|_| ProviderError::Other("Failed to serialize tokens".into()))?,
        );

        let account = Self::token_account_key(provider, profile_id);
        // An account that cannot be read refuses before any write: taken for
        // none, the legacy singleton would be written in the shared vault,
        // where the legacy owner reads it, for whichever account is active.
        let user = self.token_write_user().map_err(token_owner_unresolved)?;

        if let Some(user) = Self::private_token_user(user)? {
            if crate::credential_store::CredentialStore::from_cache().is_none() {
                let _ = crate::credential_store::CredentialStore::init();
            }
            let store =
                crate::credential_store::CredentialStore::from_cache().ok_or_else(|| {
                    ProviderError::Other(
                        "Credential vault is not open; tokens not stored".to_string(),
                    )
                })?;
            crate::user_partitions::store_signed_in_credential_for_user(
                &store, user, &account, "oauth", &json,
            )
            .map_err(|e| ProviderError::Other(format!("Failed to store tokens: {}", e)))?;
            info!("Tokens stored in user partition for {:?}", provider);
            // A new authorization replaces the chain a refresh kept.
            drop_pending_rotation(Some(user), &account, None);
            return Ok(());
        }

        // Store in universal vault
        if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
            Self::store_vault_tokens(&store, user, &account, profile_id, &json)?;
            info!("Tokens stored in credential vault for {:?}", provider);
            drop_pending_rotation(user, &account, None);
            return Ok(());
        }

        // Vault not open: try auto-initializing vault first
        if crate::credential_store::CredentialStore::init().is_ok() {
            if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
                Self::store_vault_tokens(&store, user, &account, profile_id, &json)?;
                info!("Tokens stored in auto-initialized vault for {:?}", provider);
                drop_pending_rotation(user, &account, None);
                return Ok(());
            }
        }

        // Vault requires master password: store in memory only (never on disk unencrypted)
        if let Ok(mut cache) = MEMORY_TOKEN_CACHE.lock() {
            let map = cache.get_or_insert_with(HashMap::new);
            insert_memory_record(map, &account, json.to_string());
        }

        info!("Tokens stored in memory for {:?} (vault locked)", provider);
        drop_pending_rotation(user, &account, None);
        Ok(())
    }

    /// Load tokens for the given provider/profile pair. When `profile_id` is
    /// non-empty and the proven legacy owner's per-profile key misses the vault,
    /// the legacy singleton key is consulted as a one-shot fallback: on hit the
    /// value is rebound under the per-profile key and the legacy entry is removed.
    /// Other users never inherit global, memory-cached or plaintext legacy tokens.
    pub fn load_tokens(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
    ) -> Result<StoredTokens, ProviderError> {
        self.load_token_record(provider, profile_id)
            .map(|record| record.tokens)
    }

    /// The public client id recorded with the stored tokens (the app that
    /// authorized them), `None` for a record written before it was kept.
    pub fn token_client_id(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
    ) -> Result<Option<String>, ProviderError> {
        self.load_token_record(provider, profile_id)
            .map(|record| record.client_id)
    }

    /// The region recorded with the stored tokens (the one whose host issued
    /// them), `None` for a record written before it was kept.
    pub(crate) fn token_region(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
    ) -> Result<Option<String>, ProviderError> {
        self.load_token_record(provider, profile_id)
            .map(|record| record.region.as_deref().and_then(recorded_region))
    }

    /// Record with the stored tokens the region whose host accepted
    /// `access_token`, when they name another or none. The sign-in stays the
    /// same one, and one made meanwhile, with another token, is left alone.
    pub(crate) fn keep_token_region(
        &self,
        config: &OAuthConfig,
        access_token: &str,
        region: &str,
    ) -> Result<(), ProviderError> {
        let mut observed = self.load_token_record(config.provider, &config.profile_id)?;
        let accepted = recorded_region(region);
        if accepted.is_none()
            || observed.tokens.access_token != access_token
            || observed.region.as_deref().and_then(recorded_region) == accepted
        {
            return Ok(());
        }
        observed.region = accepted;
        let account = Self::token_account_key(config.provider, &config.profile_id);
        self.persist_refreshed_record(&account, &observed, &observed.tokens)
    }

    fn decode_record(
        json: &str,
        source: TokenSource,
        credential_owner: Option<i64>,
    ) -> Result<TokenRecord, ProviderError> {
        let mut record: TokenRecord = serde_json::from_str(json)
            .map_err(|_| ProviderError::Other("Failed to parse tokens".into()))?;
        record.raw = Zeroizing::new(json.to_owned());
        record.source = source;
        record.credential_owner = credential_owner;
        Ok(record)
    }

    pub(crate) fn sync_owner_identity(
        &self,
        config: &OAuthConfig,
    ) -> Result<Zeroizing<String>, ProviderError> {
        let account = Self::token_account_key(config.provider, &config.profile_id);
        if !self
            .token_owners
            .lock()
            .map_err(|_| token_owner_changed())?
            .contains_key(&account)
        {
            return Err(token_owner_changed());
        }
        let record = self.load_token_record(config.provider, &config.profile_id)?;
        self.verify_token_owner(&account, &record)?;
        serde_json::to_string(&(record.credential_owner, record.family()?, config))
            .map(Zeroizing::new)
            .map_err(|_| token_owner_changed())
    }

    fn verify_token_owner(&self, account: &str, record: &TokenRecord) -> Result<(), ProviderError> {
        use subtle::ConstantTimeEq;
        let family = record.family()?;
        let mut owners = self
            .token_owners
            .lock()
            .map_err(|_| token_owner_changed())?;
        if let Some(owner) = owners.get(account) {
            if owner.user != record.credential_owner
                || !bool::from(owner.family.as_bytes().ct_eq(family.as_bytes()))
            {
                return Err(token_owner_changed());
            }
        } else {
            owners.insert(
                account.to_owned(),
                TokenOwner {
                    user: record.credential_owner,
                    family,
                },
            );
        }
        Ok(())
    }

    /// Settle the rotation a refresh of `account` could not write
    /// ([`PENDING_ROTATIONS`]), before anything reads the token for an
    /// exchange: written over the record the refresh read, while the record
    /// is still that one, and then the token the next read returns; kept,
    /// with no exchange, while the row is still withheld
    /// (`ProviderError::TargetChanged`, as the refresh that filed it
    /// reported); dropped once the record changed (a sign-in, a sign-out or
    /// another refresh replaced it). A write that fails again keeps it and
    /// fails the read, so no exchange spends the retired refresh token.
    fn settle_pending_rotation(&self, account: &str) -> Result<(), ProviderError> {
        use crate::user_partitions::RefreshOutcome;
        let owner = crate::user_partitions::credential_owner_and_fallback(self.credential_user)
            .map_err(|e| ProviderError::Other(format!("Failed to resolve token owner: {e}")))?
            .0;
        let Some(pending) = pending_rotations()
            .get(&(owner, account.to_owned()))
            .cloned()
        else {
            return Ok(());
        };
        let written = match pending.source {
            PendingSource::Partition(user) => (|| {
                let store = crate::credential_store::CredentialStore::from_cache()
                    .ok_or_else(|| crate::user_partitions::VAULT_NOT_OPEN.to_owned())?;
                crate::user_partitions::init_or_migrate_cli(&store)?;
                let conn = crate::user_partitions::open_or_init_cli()?;
                let key = Zeroizing::new(store.derive_user_partition_wrapping_key());
                crate::user_partitions::replace_user_credential_if_unchanged_outcome(
                    &conn,
                    &key,
                    user,
                    account,
                    "oauth",
                    (&pending.read, &pending.record),
                    self.credential_user.is_none(),
                )
            })(),
            PendingSource::Vault => {
                let update = || -> Result<RefreshOutcome, String> {
                    let store = crate::credential_store::CredentialStore::from_cache()
                        .ok_or_else(|| crate::user_partitions::VAULT_NOT_OPEN.to_owned())?;
                    store
                        .replace_secret_if_unchanged(account, &pending.read, &pending.record)
                        .map(|written| {
                            if written {
                                RefreshOutcome::Written
                            } else {
                                RefreshOutcome::Changed
                            }
                        })
                        .map_err(|e| format!("Conditional vault write: {e}"))
                };
                if self.credential_user.is_some() {
                    update()
                } else {
                    let store = crate::credential_store::CredentialStore::from_cache();
                    crate::user_partitions::with_unchanged_active_credential_user(
                        store.as_ref(),
                        owner,
                        update,
                    )
                }
            }
        };
        match written {
            Ok(RefreshOutcome::Written) => {
                info!("OAuth: the kept refreshed authorization of {account} is saved");
                drop_pending_rotation(owner, account, Some(&pending));
                Ok(())
            }
            Ok(RefreshOutcome::Changed) => {
                info!("OAuth: the kept refreshed authorization of {account} is dropped, the saved one changed since");
                drop_pending_rotation(owner, account, Some(&pending));
                Ok(())
            }
            Ok(RefreshOutcome::Withheld) => {
                log::warn!(
                    "OAuth: the saved authorization of {account} is still withheld until the account's alignment; the refreshed one stays kept and no refresh is made"
                );
                Err(token_owner_changed())
            }
            Err(error) => Err(refresh_write_refused(error)),
        }
    }

    /// Save only to the exact source loaded before the network exchange.
    /// No mirror: the partition is authoritative, and mirroring a stale refresh
    /// could overwrite a fresh login made concurrently in the other store.
    fn persist_refreshed_record(
        &self,
        account: &str,
        observed: &TokenRecord,
        tokens: &StoredTokens,
    ) -> Result<(), ProviderError> {
        let replacement = TokenRecord {
            tokens: tokens.clone(),
            owner_family: Some(observed.family()?),
            client_id: observed.client_id.clone(),
            region: observed.region.clone(),
            source: TokenSource::Unavailable,
            credential_owner: observed.credential_owner,
            raw: Zeroizing::new(String::new()),
        };
        let json = Zeroizing::new(
            serde_json::to_string_pretty(&replacement)
                .map_err(|_| ProviderError::Other("Failed to serialize tokens".into()))?,
        );
        // The exchange is done: from here on, a write refused for anything
        // but a changed record keeps the refreshed one for the account the
        // refresh read it for ([`PENDING_ROTATIONS`]). A memory record is
        // refused only once a sign-out cleared it.
        let keep = |why: &str| {
            let source = match &observed.source {
                TokenSource::Partition(user) => PendingSource::Partition(*user),
                TokenSource::Vault => PendingSource::Vault,
                TokenSource::Memory(..) | TokenSource::Unavailable => return,
            };
            let rotation = PendingRotation {
                source,
                read: observed.raw.clone(),
                record: json.clone(),
            };
            file_pending_rotation(observed.credential_owner, account, rotation, why);
        };
        let current_owner =
            match crate::user_partitions::credential_owner_and_fallback(self.credential_user) {
                Ok((owner, _)) => owner,
                Err(_) => {
                    keep("its account could not be read");
                    return Err(token_owner_changed());
                }
            };
        if current_owner != observed.credential_owner {
            keep("another account is active now");
            return Err(token_owner_changed());
        }
        if let Some(user) = current_owner {
            if crate::user_partitions::ensure_credential_user_unlocked(user).is_err() {
                keep("its account is locked now");
                return Err(token_owner_changed());
            }
        }
        let unchanged = match &observed.source {
            TokenSource::Partition(user) => {
                let written = (|| {
                    let store = crate::credential_store::CredentialStore::from_cache()
                        .ok_or_else(|| crate::user_partitions::VAULT_NOT_OPEN.to_owned())?;
                    let conn = crate::user_partitions::open_or_init_cli()?;
                    let key = Zeroizing::new(store.derive_user_partition_wrapping_key());
                    crate::user_partitions::replace_user_credential_if_unchanged_outcome(
                        &conn,
                        &key,
                        *user,
                        account,
                        "oauth",
                        (&observed.raw, &json),
                        self.credential_user.is_none(),
                    )
                })();
                match written {
                    Ok(crate::user_partitions::RefreshOutcome::Written) => true,
                    Ok(crate::user_partitions::RefreshOutcome::Changed) => false,
                    // The row's readers withhold it now (a keystore restore
                    // set the wait since this refresh read it): not written
                    // over, and not taken as changed either.
                    Ok(crate::user_partitions::RefreshOutcome::Withheld) => {
                        keep("its row is withheld until the account's alignment");
                        return Err(token_owner_changed());
                    }
                    Err(error) => {
                        keep("its row refused the write");
                        return Err(refresh_write_refused(error));
                    }
                }
            }
            TokenSource::Vault | TokenSource::Memory(..) => {
                let update = || -> Result<bool, String> {
                    match &observed.source {
                        TokenSource::Vault => {
                            let store = crate::credential_store::CredentialStore::from_cache()
                                .ok_or_else(|| crate::user_partitions::VAULT_NOT_OPEN.to_owned())?;
                            store
                                .replace_secret_if_unchanged(account, &observed.raw, &json)
                                .map_err(|_| "Authorization changed".to_owned())
                        }
                        TokenSource::Memory(key, incarnation) => {
                            let mut cache = MEMORY_TOKEN_CACHE
                                .lock()
                                .map_err(|_| "Authorization changed".to_owned())?;
                            let Some(map) = cache.as_mut() else {
                                return Ok(false);
                            };
                            Ok(replace_memory_record(
                                map,
                                key,
                                *incarnation,
                                &observed.raw,
                                &json,
                            ))
                        }
                        _ => Ok(false),
                    }
                };
                let updated = if self.credential_user.is_some() {
                    update()
                } else {
                    let store = crate::credential_store::CredentialStore::from_cache();
                    crate::user_partitions::with_unchanged_active_credential_user(
                        store.as_ref(),
                        observed.credential_owner,
                        update,
                    )
                };
                match updated {
                    Ok(updated) => updated,
                    Err(error) => {
                        keep("the vault refused the write");
                        return Err(refresh_write_refused(error));
                    }
                }
            }
            TokenSource::Unavailable => false,
        };
        if unchanged {
            Ok(())
        } else {
            Err(token_owner_changed())
        }
    }

    fn load_token_record(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
    ) -> Result<TokenRecord, ProviderError> {
        let account = Self::token_account_key(provider, profile_id);
        let legacy = Self::legacy_token_account_key(provider);
        let (credential_user, legacy_fallback_allowed) =
            crate::user_partitions::credential_owner_and_fallback(self.credential_user).map_err(
                |e| ProviderError::Other(format!("Failed to resolve token owner: {}", e)),
            )?;

        // MUV-4: read the captured user's own partition first, including the
        // legacy singleton key. A locked owner fails here before any global,
        // memory or plaintext fallback. Only the proven legacy owner may
        // continue, and an account switch cannot change the owner mid-read.
        if let (Some(store), Some(user)) = (
            crate::credential_store::CredentialStore::from_cache(),
            credential_user,
        ) {
            crate::user_partitions::init_or_migrate_cli(&store)
                .map_err(|_| ProviderError::Other("Failed to initialize token owner".into()))?;
            let conn = crate::user_partitions::open_or_init_cli()
                .map_err(|_| ProviderError::Other("Failed to open token owner".into()))?;
            let key = Zeroizing::new(store.derive_user_partition_wrapping_key());
            // A row that may be another account's copy reads as absent, as
            // for every other reader of a private row.
            let resolved =
                crate::user_partitions::read_checked_row(&conn, &store, &key, user, &account)
                    .map_err(|e| ProviderError::Other(format!("Failed to read user tokens: {e}")))?
                    .value();
            if let Some(json) = resolved {
                return Self::decode_record(&json, TokenSource::Partition(user), credential_user);
            }
        }

        // The partition read above refuses a locked user only while the vault is
        // open; the lock alone must also stop the memory and plaintext fallbacks.
        if let Some(user) = credential_user {
            crate::user_partitions::ensure_credential_user_unlocked(user)
                .map_err(|e| ProviderError::Other(format!("Failed to read user tokens: {}", e)))?;
        }

        if !legacy_fallback_allowed {
            return Err(ProviderError::AuthenticationFailed(
                "No stored tokens for this user".to_string(),
            ));
        }

        // Try vault first under the per-profile (or legacy when profile_id is empty) key.
        if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
            if let Ok(Some(json)) = vault_token_read(&store, &account) {
                return Self::decode_record(json.as_str(), TokenSource::Vault, credential_user);
            }

            // Lazy migration: per-profile key missing, legacy hit ➜ rebind + remove.
            if !profile_id.is_empty() {
                // A rotation kept pending under the singleton is settled
                // first: the move below carries what the settle writes,
                // not the stale record the rotation replaced. A successor
                // the settle wrote to the singleton's partition row is the
                // live chain: an empty profile adopts it from the row, and
                // the vault copy of the spent predecessor is not moved.
                let (partition_successor, had_pending, vault_predecessor) = {
                    let pending = pending_rotations();
                    let kept = pending.get(&(credential_user, legacy.clone()));
                    let vault_predecessor = kept.and_then(|pending| match pending.source {
                        PendingSource::Vault => Some(pending.read.clone()),
                        PendingSource::Partition(_) => None,
                    });
                    (
                        kept.and_then(|pending| match pending.source {
                            PendingSource::Partition(user) => {
                                Some((user, pending.read.clone(), pending.record.clone()))
                            }
                            PendingSource::Vault => None,
                        }),
                        kept.is_some(),
                        vault_predecessor,
                    )
                };
                let partition_pending = partition_successor.is_some();
                crate::credential_store::off_async_worker(|| {
                    self.settle_pending_rotation(&legacy)
                })?;
                if let Some((user, predecessor, successor)) = partition_successor {
                    let conn = crate::user_partitions::open_or_init_cli()
                        .map_err(|_| ProviderError::Other("Failed to open token owner".into()))?;
                    let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                    let row = crate::user_partitions::read_checked_row(
                        &conn, &store, &root, user, &legacy,
                    )
                    .map_err(|e| ProviderError::Other(format!("Failed to read user tokens: {e}")))?
                    .value();
                    if row.as_deref().map(|v| v.as_str()) == Some(successor.as_str()) {
                        // The adoption is written only while the profile's
                        // row is still absent, checked and written in one
                        // transaction: a sign-in that stored it in between
                        // wins, and its record, not the successor, is the
                        // chain this load returns.
                        let written = crate::user_partitions::swap_user_credential_if(
                            &conn,
                            &root,
                            user,
                            &account,
                            "oauth",
                            None,
                            Some(successor.as_str()),
                        )
                        .map_err(|e| {
                            ProviderError::Other(format!("Failed to adopt tokens: {e}"))
                        })?;
                        if !written {
                            #[cfg(test)]
                            adoption_winner_read_hook();
                            let winner = crate::user_partitions::read_checked_row(
                                &conn, &store, &root, user, &account,
                            )
                            .map_err(|e| {
                                ProviderError::Other(format!("Failed to read user tokens: {e}"))
                            })?
                            .value();
                            if let Some(json) = winner {
                                return Self::decode_record(
                                    &json,
                                    TokenSource::Partition(user),
                                    credential_user,
                                );
                            }
                            // The re-read found no row: the swap lost to a
                            // delete, not to a stored record, so nothing was
                            // adopted and no successor is returned. The
                            // singleton's row stays for the next load.
                            return Err(token_owner_changed());
                        }
                        let _ = crate::user_partitions::delete_user_credential_where(
                            &store,
                            user,
                            &legacy,
                            &|current| current == successor.as_str(),
                        );
                        let _ = store.delete_secret_if_unchanged(&legacy, predecessor.as_str());
                        return Self::decode_record(
                            &successor,
                            TokenSource::Partition(user),
                            credential_user,
                        );
                    }
                }
                // The journal arm above returns only while the singleton's
                // row still holds the successor it kept: an import that
                // replaced that row since, or a settle that dropped the
                // pending, leaves the row as the live chain and the vault
                // possibly holding the spent predecessor. Whenever the arm
                // did not return, the row, not the vault, is what migrates;
                // the vault is read back only while the row is absent. A
                // value equal to the adopted chain is the same copy and is
                // consumed; an unequal value leaves only while it is the
                // spent predecessor of this same authorization
                // (owner_family absent or the chain's), so a fresh
                // sign-in's family stays. A pending kept
                // in the vault is the exception: its successor lands in the
                // vault, so the row still holds only the spent predecessor
                // and must not be adopted.
                if !had_pending || partition_pending {
                    if let Some(user) = credential_user {
                        let conn = crate::user_partitions::open_or_init_cli().map_err(|_| {
                            ProviderError::Other("Failed to open token owner".into())
                        })?;
                        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                        let chain = crate::user_partitions::read_checked_row(
                            &conn, &store, &root, user, &legacy,
                        )
                        .map_err(|e| {
                            ProviderError::Other(format!("Failed to read user tokens: {e}"))
                        })?
                        .value();
                        if let Some(chain) = chain {
                            let adopted = Self::decode_record(
                                &chain,
                                TokenSource::Unavailable,
                                credential_user,
                            )?;
                            // The vault singleton is captured before the
                            // adoption swap: the cleanup below may remove
                            // only this observed value, and only while it
                            // still holds it.
                            let vault_before = store.get(&legacy).ok();
                            let written = crate::user_partitions::swap_user_credential_if(
                                &conn,
                                &root,
                                user,
                                &account,
                                "oauth",
                                None,
                                Some(chain.as_str()),
                            )
                            .map_err(|e| {
                                ProviderError::Other(format!("Failed to adopt tokens: {e}"))
                            })?;
                            if !written {
                                #[cfg(test)]
                                adoption_winner_read_hook();
                                let winner = crate::user_partitions::read_checked_row(
                                    &conn, &store, &root, user, &account,
                                )
                                .map_err(|e| {
                                    ProviderError::Other(format!("Failed to read user tokens: {e}"))
                                })?
                                .value();
                                if let Some(json) = winner {
                                    return Self::decode_record(
                                        &json,
                                        TokenSource::Partition(user),
                                        credential_user,
                                    );
                                }
                                // The re-read found no row: the swap lost to
                                // a delete, not to a stored record, so nothing
                                // was adopted and no chain is returned. The
                                // singleton's row stays for the next load.
                                return Err(token_owner_changed());
                            }
                            let _ = crate::user_partitions::delete_user_credential_where(
                                &store,
                                user,
                                &legacy,
                                &|current| current == chain.as_str(),
                            );
                            if let Some(vault) = vault_before {
                                // An equal copy of the adopted record is
                                // consumed, so a second empty profile does
                                // not adopt it again. An unequal value
                                // leaves only while it is the spent
                                // predecessor of this same authorization:
                                // owner_family absent or the adopted
                                // chain's. A fresh sign-in's family and a
                                // value another writer stored after the
                                // capture stay.
                                let consume = if vault == chain.as_str() {
                                    true
                                } else {
                                    let chain_family = adopted.family().ok();
                                    Self::decode_record(
                                        &vault,
                                        TokenSource::Unavailable,
                                        credential_user,
                                    )
                                    .ok()
                                    .is_some_and(|record| {
                                        match &record.owner_family {
                                            None => true,
                                            Some(family) => {
                                                chain_family.as_deref() == Some(family.as_str())
                                            }
                                        }
                                    })
                                };
                                if consume {
                                    let _ = store.delete_secret_if_unchanged(&legacy, &vault);
                                }
                            }
                            return Self::decode_record(
                                &chain,
                                TokenSource::Partition(user),
                                credential_user,
                            );
                        }
                    }
                }
                if let Ok(Some(json)) = vault_token_read(&store, &legacy) {
                    Self::decode_record(json.as_str(), TokenSource::Unavailable, credential_user)?;
                    let moved = store
                        .move_secret_if_unchanged(&legacy, &account, json.as_str())
                        .map_err(|_| token_owner_changed())?;
                    // A concurrent authorization wins. Re-read the actual
                    // destination, not the stale singleton we inspected; a
                    // blocked destination reads as absent and cannot be
                    // handed to a connection either.
                    let destination =
                        vault_token_read(&store, &account).map_err(|_| token_owner_changed())?;
                    if moved || destination.is_some() {
                        // The partition singleton still holds the record
                        // the vault successor replaced: it leaves only
                        // while it is still that predecessor, so a
                        // different row written meanwhile stays.
                        if let (Some(user), Some(predecessor)) =
                            (credential_user, vault_predecessor.as_ref())
                        {
                            let _ = crate::user_partitions::delete_user_credential_where(
                                &store,
                                user,
                                &legacy,
                                &|current| current == predecessor.as_str(),
                            );
                        }
                        let current = destination.ok_or_else(token_owner_changed)?;
                        return Self::decode_record(
                            current.as_str(),
                            TokenSource::Vault,
                            credential_user,
                        );
                    }
                    return Err(token_owner_changed());
                }
            }
        }

        // Fallback: try in-memory cache (mirror of the vault layout above,
        // its lazy migration included). The singleton's pending rotation is
        // settled first here too, so the adoption moves the live chain.
        crate::credential_store::off_async_worker(|| self.settle_pending_rotation(&legacy))?;
        if let Ok(mut cache) = MEMORY_TOKEN_CACHE.lock() {
            if let Some(map) = cache.as_mut() {
                let adopted =
                    adopt_memory_record(map, &account, &legacy, !profile_id.is_empty(), |json| {
                        Self::decode_record(json, TokenSource::Unavailable, credential_user)
                            .map(drop)
                    })?;
                if let Some(json) = adopted {
                    // The memory copy is the same token the vault block
                    // record hides: while the record stands it reads as
                    // absent here too.
                    if !crate::user_partitions::vault_secret_is_blocked(&account).map_err(|e| {
                        ProviderError::Other(format!("Failed to read user tokens: {e}"))
                    })? {
                        let incarnation = memory_incarnation(map, &account);
                        return Self::decode_record(
                            &json,
                            TokenSource::Memory(account.clone(), incarnation),
                            credential_user,
                        );
                    }
                }
            }
        }

        // And before the plaintext singleton is claimed for the vault.
        crate::credential_store::off_async_worker(|| self.settle_pending_rotation(&legacy))?;
        let legacy_path =
            Self::token_dir()?.join(format!("oauth2_{:?}.json", provider).to_lowercase());
        with_stored_legacy_token_claim(&MEMORY_TOKEN_CACHE, &legacy_path, |cache, claimed| {
            let observed_legacy_revision =
                legacy_revision(provider).load(std::sync::atomic::Ordering::SeqCst);
            let json = Zeroizing::new(std::fs::read_to_string(&claimed.path).map_err(|_| {
                ProviderError::AuthenticationFailed("Could not read legacy authorization".into())
            })?);
            Self::decode_record(&json, TokenSource::Unavailable, credential_user)?;
            if crate::credential_store::CredentialStore::from_cache().is_none() {
                let _ = crate::credential_store::CredentialStore::init();
            }
            let Some(store) = crate::credential_store::CredentialStore::from_cache() else {
                // Establish an exact CAS-writable source before any refresh can
                // consume a rotating token. A concurrent fresh memory login wins.
                // Drop still restores the old file without clobbering a new one.
                if legacy_revision(provider).load(std::sync::atomic::Ordering::SeqCst)
                    != observed_legacy_revision
                {
                    claimed.discard()?;
                    return Err(token_owner_changed());
                }
                let newer_login = cache.as_ref().is_some_and(|map| map.contains_key(&account));
                let result = Self::remember_legacy_in_memory(
                    cache,
                    legacy_revision(provider),
                    observed_legacy_revision,
                    account,
                    &json,
                    credential_user,
                )?;
                if newer_login {
                    claimed.discard()?;
                }
                return Ok(result);
            };
            Self::migrate_claimed_to_vault(&store, &account, &json, credential_user, claimed)
        })
    }

    fn migrate_claimed_to_vault(
        store: &crate::credential_store::CredentialStore,
        account: &str,
        json: &str,
        credential_user: Option<i64>,
        claimed: ClaimedTokenFile,
    ) -> Result<TokenRecord, ProviderError> {
        store
            .store_secret_if_absent(account, json)
            .map_err(|_| token_owner_changed())?;
        // `store_secret_if_absent` does not overwrite a blocked value, and
        // the block reads as absent here: the claimed file cannot become
        // the live token.
        let current = vault_token_read(store, account)
            .map_err(|_| token_owner_changed())?
            .ok_or_else(token_owner_changed)?;
        let result = Self::decode_record(current.as_str(), TokenSource::Vault, credential_user)?;
        // A newer login also consumes this obsolete legacy candidate. Restoring
        // it would let a second profile silently import the old cloud account.
        claimed.discard()?;
        Ok(result)
    }

    fn remember_legacy_in_memory(
        cache: &mut Option<HashMap<String, String>>,
        revision: &std::sync::atomic::AtomicU64,
        observed: u64,
        account: String,
        json: &str,
        user: Option<i64>,
    ) -> Result<TokenRecord, ProviderError> {
        if revision.load(std::sync::atomic::Ordering::SeqCst) != observed {
            return Err(token_owner_changed());
        }
        let map = cache.get_or_insert_with(HashMap::new);
        if !map.contains_key(&account) {
            insert_memory_record(map, &account, json.to_owned());
        }
        let source = TokenSource::Memory(account.clone(), memory_incarnation(map, &account));
        Self::decode_record(&map[&account], source, user)
    }

    /// Delete tokens from credential vault, memory cache, and legacy files
    /// for the given provider/profile pair. With an empty `profile_id` this
    /// targets the legacy singleton key. Plaintext file remnants and
    /// per-provider keyring entries are cleared too. Issue #214.
    pub fn delete_tokens(
        &self,
        provider: OAuthProvider,
        profile_id: &str,
    ) -> Result<(), ProviderError> {
        let account = Self::token_account_key(provider, profile_id);

        // Who owns this sign-out and whether it reaches the legacy owner's
        // copies, resolved once, before any wait, and used for the whole
        // cleanup: a switch meanwhile cannot split the two decisions.
        let (owner, legacy_owner) =
            crate::user_partitions::credential_owner_and_fallback(self.credential_user)
                .map_err(|e| ProviderError::Other(format!("Failed to resolve token owner: {e}")))?;
        signout_step("resolved");
        // A non-owner's tokens live only in its partition: the global key,
        // memory cache and plaintext files belong to the legacy owner.
        if let (Some(user), false) = (owner, legacy_owner) {
            let conn = crate::user_partitions::open_or_init_cli()
                .map_err(|e| ProviderError::Other(format!("Failed to delete tokens: {}", e)))?;
            // The record the sign-out removes, read before it goes: the kept
            // rotation is dropped only while it was filed for THIS chain, so
            // a successor filed for a credential stored after the delete is
            // another chain's and stays. A delete refused below keeps every
            // copy AND the pending rotation, still the live chain.
            let held = crate::credential_store::CredentialStore::from_cache()
                .and_then(|store| {
                    crate::user_partitions::resolve_credential_for_user(&store, user, &account)
                        .ok()
                        .flatten()
                })
                .map(|value| value.to_string());
            crate::user_partitions::delete_user_credential_for(&conn, user, &account)
                .map_err(|e| ProviderError::Other(format!("Failed to delete tokens: {}", e)))?;
            info!("Tokens deleted from user partition for {:?}", provider);
            if let Some(read) = held.as_deref() {
                drop_pending_rotation_for_record(owner, &account, read);
            }
            // Nothing was read to delete: there is no record a kept
            // rotation's `read` can be compared with, and a successor
            // filed meanwhile is another chain's. It stays; one whose
            // record is gone settles to Changed on the next exchange.
            return Ok(());
        }

        // MUV-4: drop the per-profile token from the user's partition too,
        // but only once the sign-out holds its lock (below): a sign-out refused
        // for the lock must leave every copy in place. The account is resolved
        // now, before the wait: a switch while the lock is awaited must not
        // move the delete to another account's row with the same profile id.
        let partition_user = if profile_id.is_empty() { None } else { owner };
        let unmirror = || -> Result<(), ProviderError> {
            let Some(user) = partition_user else {
                return Ok(());
            };
            // Fallible: a partition copy that could not be removed fails the
            // sign-out before the vault, the cache or the legacy files go.
            crate::user_partitions::try_unmirror_active_credential(user, &account)
                .map_err(|e| ProviderError::Other(format!("Failed to delete tokens: {e}")))
        };

        // The pending rotation is dropped only once the cleanup can proceed:
        // a sign-out refused below leaves every copy in place, and the
        // rotation filed for it is still the live chain. And only while it
        // was filed for the record this sign-out removes: a successor filed
        // for a credential stored after the vault deletion is another
        // chain's and stays.
        let json_path =
            Self::token_dir()?.join(format!("oauth2_{:?}.json", provider).to_lowercase());
        let held = crate::credential_store::CredentialStore::from_cache()
            .and_then(|store| store.get_secret(&account).ok())
            .map(|value| value.to_string());
        Self::delete_shared_tokens(
            provider,
            &account,
            &json_path,
            LegacyTokenGuard::acquire_for_signout,
            unmirror,
        )?;
        if let Some(read) = held.as_deref() {
            drop_pending_rotation_for_record(owner, &account, read);
        }
        // As above: with no record read there is nothing to compare a
        // kept rotation's `read` with, so none is this sign-out's to
        // drop; a stale one settles to Changed on the next exchange.
        Ok(())
    }

    /// The part of [`Self::delete_tokens`] the legacy owner's copies share:
    /// take the sign-out lock first, then remove the partition mirror, the
    /// vault entry, the memory cache and the legacy files, all under it.
    fn delete_shared_tokens(
        provider: OAuthProvider,
        account: &str,
        json_path: &std::path::Path,
        lock: impl FnOnce(&std::path::Path) -> Result<LegacyTokenGuard, ProviderError>,
        unmirror: impl FnOnce() -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        let process = lock(json_path)?;
        // Under the lock, the partition copy first: if it cannot be removed,
        // nothing else is, not even the recovery claims the guard below
        // purges before the vault and the cache.
        unmirror()?;
        with_legacy_signout_guard(&MEMORY_TOKEN_CACHE, json_path, process, |cache| {
            // Delete from vault
            if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
                store.delete(account).map_err(|_| token_owner_changed())?;
            }
            invalidate_memory_tokens(cache, legacy_revision(provider), account);
            // The legacy files are the ones next to the `json_path` this
            // sign-out holds the lock for, never a path found again here: a
            // second lookup would leave the lock's folder (a test's fixture)
            // for the app's real token folder.
            if json_path.exists() {
                let _ = crate::credential_store::secure_delete(json_path);
            }
            let enc_path = json_path.with_extension("enc");
            if enc_path.exists() {
                let _ = crate::credential_store::secure_delete(&enc_path);
            }
            Ok(())
        })?;

        info!("Tokens deleted for {:?}", provider);
        Ok(())
    }

    /// Check if tokens exist for the given provider/profile pair. Honours the
    /// same lazy-migration rules as `load_tokens`. Issue #214.
    pub fn has_tokens(&self, provider: OAuthProvider, profile_id: &str) -> bool {
        self.load_tokens(provider, profile_id).is_ok()
    }

    /// Create OAuth2 client from config (v5 builder API)
    fn create_client(&self, config: &OAuthConfig) -> Result<ConfiguredClient, ProviderError> {
        let client_id = ClientId::new(config.client_id.clone());

        let auth_url = AuthUrl::new(config.auth_url.clone())
            .map_err(|e| ProviderError::Other(format!("Invalid auth URL: {}", e)))?;

        let token_url = TokenUrl::new(config.token_url.clone())
            .map_err(|e| ProviderError::Other(format!("Invalid token URL: {}", e)))?;

        let redirect_url = RedirectUrl::new(config.redirect_uri.clone())
            .map_err(|e| ProviderError::Other(format!("Invalid redirect URL: {}", e)))?;

        let mut client = BasicClient::new(client_id)
            .set_auth_uri(auth_url)
            .set_token_uri(token_url)
            .set_redirect_uri(redirect_url);

        if let Some(ref secret) = config.client_secret {
            client = client.set_client_secret(ClientSecret::new(secret.clone()));
        }

        Ok(client)
    }
}

impl Default for OAuth2Manager {
    fn default() -> Self {
        Self::new()
    }
}

/// Bind the OAuth2 callback listener on a specific port (0 = ephemeral).
/// Returns the listener and the actual port assigned by the OS.
pub async fn bind_callback_listener_on_port(
    port: u16,
) -> Result<(tokio::net::TcpListener, u16), ProviderError> {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind(format!("127.0.0.1:{}", port))
        .await
        .map_err(|e| {
            ProviderError::Other(format!(
                "Failed to bind callback server on port {}: {}",
                port, e
            ))
        })?;

    let actual_port = listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| ProviderError::Other(format!("Failed to get local port: {}", e)))?;

    info!("OAuth callback listener bound on port {}", actual_port);
    Ok((listener, actual_port))
}

/// Read only the `state` parameter out of a callback request, without failing on
/// anything else in it.
///
/// The full parser refuses a request carrying an `error` parameter, which is the
/// right answer for the callback we are waiting for and the wrong one for a
/// stray request from some other local process: it would abort the flow. So the
/// state is read first and used to decide whether the request is ours at all.
fn callback_state(request: &str) -> Option<String> {
    let line = request.lines().next()?;
    let target = line.split_whitespace().nth(1)?;
    let query = target.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some(("state", value)) = pair.split_once('=') {
            return Some(urlencoding::decode(value).ok()?.to_string());
        }
    }
    None
}

/// Wait for the OAuth2 callback that belongs to THIS flow on an already-bound
/// listener. Returns (code, state) extracted from the callback request.
///
/// Several providers require a fixed redirect port, so the listener sits on a
/// well-known local port during the flow. It used to accept exactly one
/// connection and hand whatever arrived to the caller, which meant any local
/// process that reached the port first consumed the single accept and the real
/// browser redirect then found nothing listening. State and PKCE stop that from
/// becoming account injection; they do not stop it from being a denial of
/// service. So requests that are not ours are answered and ignored, and the
/// listener keeps waiting until the expected state arrives or the deadline
/// passes.
pub async fn wait_for_callback(
    listener: tokio::net::TcpListener,
    expected_state: &str,
) -> Result<(String, String), ProviderError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration, Instant};

    // A3-01: bounded overall, so an endless stream of stray requests cannot keep
    // the flow alive forever. The budget is for the whole wait, not per accept.
    //
    // Five minutes, matching the timeout the callers already wrap this in. The
    // previous two minutes made theirs unreachable, so a sign-in with a slow
    // second factor failed at two minutes against a promise of five.
    let deadline = Instant::now() + Duration::from_secs(300);
    // A browser sends its request immediately after connecting, so a socket that
    // has said nothing in this long is not the callback. It has to be SHORT: the
    // loop is sequential, so every stalled connection delays the real redirect
    // by exactly this much, and a handful of them at thirty seconds each used to
    // eat the whole budget while the genuine request waited in the backlog.
    const READ_TIMEOUT: Duration = Duration::from_secs(5);
    let (mut socket, code, state) = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProviderError::Timeout);
        }
        let (mut socket, _): (tokio::net::TcpStream, _) = timeout(remaining, listener.accept())
            .await
            .map_err(|_| ProviderError::Timeout)?
            .map_err(|e| ProviderError::Other(format!("Failed to accept connection: {}", e)))?;

        let mut buffer = vec![0u8; 4096];
        // A3-01: Timeout on read to prevent slow-loris style attacks on the
        // callback socket. Capped by what is left of the overall budget too, so
        // the real ceiling is the deadline rather than the deadline plus one
        // more read.
        let read_budget = READ_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
        let n: usize = match timeout(read_budget, socket.read(&mut buffer)).await {
            Ok(Ok(n)) => n,
            // A connection that stalls or dies is not the callback: drop it and
            // keep listening rather than ending the flow on someone else's socket.
            _ => continue,
        };
        let request = String::from_utf8_lossy(&buffer[..n]).into_owned();

        if callback_state(&request).as_deref() != Some(expected_state) {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nThis is not the AeroFTP authorization AeroFTP is waiting for.\n",
                )
                .await;
            continue;
        }

        // The state matches, so this request IS ours: from here a failure is a
        // real failure of this flow (the user denied access, for instance) and
        // must be surfaced rather than waited out.
        let (code, state) = parse_callback_request(&request)?;
        break (socket, code, state);
    };

    // Send success response with proper UTF-8 charset - Professional branded page
    let response = r#"HTTP/1.1 200 OK
Content-Type: text/html; charset=utf-8
Connection: close

<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>AeroFTP - Authorization Complete</title>
    <style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        
        body {
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Oxygen, Ubuntu, sans-serif;
            min-height: 100vh;
            display: flex;
            justify-content: center;
            align-items: center;
            background: linear-gradient(135deg, #0f0f1a 0%, #1a1a2e 50%, #16213e 100%);
            color: #fff;
            overflow: hidden;
        }
        
        /* Animated background particles */
        .bg-particles {
            position: fixed;
            top: 0;
            left: 0;
            width: 100%;
            height: 100%;
            pointer-events: none;
            overflow: hidden;
            z-index: 0;
        }
        
        .particle {
            position: absolute;
            width: 4px;
            height: 4px;
            background: rgba(0, 212, 255, 0.3);
            border-radius: 50%;
            animation: float 15s infinite;
        }
        
        .particle:nth-child(1) { left: 10%; animation-delay: 0s; }
        .particle:nth-child(2) { left: 20%; animation-delay: 2s; }
        .particle:nth-child(3) { left: 30%; animation-delay: 4s; }
        .particle:nth-child(4) { left: 40%; animation-delay: 6s; }
        .particle:nth-child(5) { left: 50%; animation-delay: 8s; }
        .particle:nth-child(6) { left: 60%; animation-delay: 10s; }
        .particle:nth-child(7) { left: 70%; animation-delay: 12s; }
        .particle:nth-child(8) { left: 80%; animation-delay: 14s; }
        .particle:nth-child(9) { left: 90%; animation-delay: 1s; }
        .particle:nth-child(10) { left: 95%; animation-delay: 3s; }
        
        @keyframes float {
            0%, 100% { transform: translateY(100vh) scale(0); opacity: 0; }
            10% { opacity: 1; }
            90% { opacity: 1; }
            100% { transform: translateY(-100vh) scale(1); opacity: 0; }
        }
        
        .container {
            position: relative;
            z-index: 1;
            text-align: center;
            padding: 60px 30px;
            background: rgba(22, 33, 62, 0.8);
            backdrop-filter: blur(20px);
            border-radius: 24px;
            box-shadow: 0 25px 80px rgba(0, 0, 0, 0.5), 0 0 0 1px rgba(255, 255, 255, 0.1);
            max-width: 440px;
            animation: slideUp 0.6s ease-out;
        }
        
        @keyframes slideUp {
            from { opacity: 0; transform: translateY(30px); }
            to { opacity: 1; transform: translateY(0); }
        }
        
        /* Logo */
        .logo {
            margin-bottom: 30px;
        }
        
        .logo img {
            height: 80px;
            filter: drop-shadow(0 4px 20px rgba(0, 212, 255, 0.4));
        }
        
        .app-name {
            font-size: 28px;
            font-weight: 700;
            background: linear-gradient(135deg, #00d4ff, #0099ff);
            -webkit-background-clip: text;
            -webkit-text-fill-color: transparent;
            background-clip: text;
            margin-top: 12px;
            letter-spacing: -0.5px;
        }
        
        /* Success icon */
        .success-icon {
            width: 90px;
            height: 90px;
            margin: 20px auto 30px;
            background: linear-gradient(135deg, #00d4ff, #00ff88);
            border-radius: 50%;
            display: flex;
            justify-content: center;
            align-items: center;
            animation: pulse 2s infinite;
            box-shadow: 0 10px 40px rgba(0, 212, 255, 0.3);
        }
        
        @keyframes pulse {
            0%, 100% { box-shadow: 0 10px 40px rgba(0, 212, 255, 0.3); }
            50% { box-shadow: 0 10px 60px rgba(0, 212, 255, 0.5); }
        }
        
        .success-icon svg {
            width: 45px;
            height: 45px;
            stroke: #fff;
            stroke-width: 3;
            fill: none;
            animation: checkmark 0.8s ease-out 0.3s both;
        }
        
        @keyframes checkmark {
            from { stroke-dashoffset: 50; }
            to { stroke-dashoffset: 0; }
        }
        
        .success-icon svg path {
            stroke-dasharray: 50;
            stroke-dashoffset: 0;
        }
        
        h1 {
            font-size: 26px;
            font-weight: 600;
            color: #fff;
            margin-bottom: 12px;
        }
        
        .subtitle {
            font-size: 16px;
            color: rgba(255, 255, 255, 0.7);
            line-height: 1.6;
            margin-bottom: 30px;
        }
        
        .provider-badge {
            display: inline-flex;
            align-items: center;
            gap: 8px;
            padding: 10px 20px;
            background: rgba(255, 255, 255, 0.1);
            border-radius: 30px;
            font-size: 14px;
            color: rgba(255, 255, 255, 0.9);
            margin-bottom: 30px;
        }
        
        .provider-badge svg {
            width: 20px;
            height: 20px;
        }
        
        .close-hint {
            font-size: 13px;
            color: rgba(255, 255, 255, 0.5);
            padding-top: 20px;
            border-top: 1px solid rgba(255, 255, 255, 0.1);
        }
        
        .close-hint kbd {
            display: inline-block;
            padding: 2px 8px;
            background: rgba(255, 255, 255, 0.1);
            border-radius: 4px;
            font-family: monospace;
            font-size: 12px;
            margin: 0 2px;
        }
    </style>
</head>
<body>
    <div class="bg-particles">
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
        <div class="particle"></div>
    </div>
    
    <div class="container">
        <div class="logo">
            <div class="app-name">AeroFTP</div>
        </div>
        
        <div class="success-icon">
            <svg viewBox="0 0 24 24">
                <path d="M5 13l4 4L19 7" stroke-linecap="round" stroke-linejoin="round"/>
            </svg>
        </div>
        
        <h1>Authorization Successful</h1>
        <p class="subtitle">Your cloud account has been connected securely.<br>You're all set to access your files!</p>
        
        <div class="provider-badge">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                <path d="M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5"/>
            </svg>
            Cloud Storage Connected
        </div>
        
        <p class="close-hint">You can close this tab and return to AeroFTP<br>or press <kbd>Ctrl</kbd> + <kbd>W</kbd></p>
    </div>
    
    <script>
        // Auto-close after 5 seconds (optional)
        // setTimeout(() => window.close(), 5000);
    </script>
</body>
</html>"#;

    let _: () = socket
        .write_all(response.as_bytes())
        .await
        .map_err(|e| ProviderError::Other(format!("Failed to send response: {}", e)))?;

    Ok((code, state))
}

/// Parse OAuth callback request to extract code and state
fn parse_callback_request(request: &str) -> Result<(String, String), ProviderError> {
    // Find the GET line
    let first_line = request
        .lines()
        .next()
        .ok_or_else(|| ProviderError::AuthenticationFailed("Empty request".to_string()))?;

    // Extract path: GET /callback?code=xxx&state=yyy HTTP/1.1
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(ProviderError::AuthenticationFailed(
            "Invalid request format".to_string(),
        ));
    }

    let path = parts[1];
    let query_start = path
        .find('?')
        .ok_or_else(|| ProviderError::AuthenticationFailed("No query parameters".to_string()))?;

    let query = &path[query_start + 1..];

    let mut code = None;
    let mut state = None;

    for param in query.split('&') {
        let mut kv = param.splitn(2, '=');
        let key = kv.next().unwrap_or("");
        let value = kv.next().unwrap_or("");

        match key {
            "code" => {
                code = Some(
                    urlencoding::decode(value)
                        .map_err(|e| {
                            ProviderError::AuthenticationFailed(format!(
                                "Invalid URL encoding in code: {}",
                                e
                            ))
                        })?
                        .to_string(),
                )
            }
            "state" => {
                state = Some(
                    urlencoding::decode(value)
                        .map_err(|e| {
                            ProviderError::AuthenticationFailed(format!(
                                "Invalid URL encoding in state: {}",
                                e
                            ))
                        })?
                        .to_string(),
                )
            }
            "error" => {
                return Err(ProviderError::AuthenticationFailed(format!(
                    "OAuth error: {}",
                    value
                )))
            }
            _ => {}
        }
    }

    let code =
        code.ok_or_else(|| ProviderError::AuthenticationFailed("Missing code".to_string()))?;
    let state =
        state.ok_or_else(|| ProviderError::AuthenticationFailed("Missing state".to_string()))?;

    Ok((code, state))
}

#[cfg(test)]
mod tests {
    /// Requested 144: the region goes with the token through every rewrite of
    /// the record, and a sign-in replaces it with its own.
    #[test]
    fn the_region_stays_with_the_token_when_its_record_is_rewritten() {
        use super::{OAuth2Manager, OAuthProvider, StoredTokens};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::the_region_stays_with_the_token_when_its_record_is_rewritten",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        CredentialStore::bootstrap_master_password("token-region-test").unwrap();
        CredentialStore::unlock_with_master("token-region-test", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let manager = OAuth2Manager::new();
        let tokens = |access: &str| StoredTokens {
            access_token: access.to_string(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".to_string(),
            scopes: vec![],
        };
        let region = || manager.token_region(OAuthProvider::PCloud, "one").unwrap();
        manager
            .store_authorization(
                OAuthProvider::PCloud,
                "one",
                &tokens("first"),
                Some("app"),
                Some("eu"),
            )
            .unwrap();
        assert_eq!(region().as_deref(), Some("eu"));
        let account = OAuth2Manager::token_account_key(OAuthProvider::PCloud, "one");
        let observed = manager
            .load_token_record(OAuthProvider::PCloud, "one")
            .unwrap();
        manager
            .persist_refreshed_record(&account, &observed, &tokens("second"))
            .unwrap();
        assert_eq!(
            manager
                .load_tokens(OAuthProvider::PCloud, "one")
                .unwrap()
                .access_token,
            "second"
        );
        assert_eq!(region().as_deref(), Some("eu"), "after the rewrite");
        manager
            .store_authorization(
                OAuthProvider::PCloud,
                "one",
                &tokens("third"),
                Some("app"),
                Some("us"),
            )
            .unwrap();
        assert_eq!(region().as_deref(), Some("us"), "after a new sign-in");
        // The host that accepted a token names its region, never the region of
        // a sign-in made meanwhile.
        let config = OAuthConfig::pcloud("app", "secret", "us").with_profile_id("one");
        manager.keep_token_region(&config, "second", "eu").unwrap();
        assert_eq!(region().as_deref(), Some("us"), "another token");
        manager.keep_token_region(&config, "third", "eu").unwrap();
        assert_eq!(region().as_deref(), Some("eu"), "the stored token");
        CredentialStore::clear_cache();
    }

    /// An imported token takes the region that came with it, never over one it
    /// names itself, and a value that is no token record is left alone.
    #[test]
    fn an_imported_token_takes_a_region_only_when_it_names_none() {
        use super::{token_json_region, token_json_with_region, StoredTokens};
        let old = r#"{"access_token":"a","refresh_token":null,"expires_at":null,"token_type":"Bearer","scopes":[]}"#;
        assert_eq!(token_json_region(old), None);
        let stamped = token_json_with_region(old, "eu");
        assert_eq!(token_json_region(&stamped).as_deref(), Some("eu"));
        let tokens: StoredTokens = serde_json::from_str(&stamped).unwrap();
        assert_eq!(tokens.access_token, "a");
        assert_eq!(token_json_with_region(&stamped, "us"), stamped);
        for (json, region) in [(old, " "), ("not json", "eu"), ("[1]", "eu")] {
            assert_eq!(token_json_with_region(json, region), json);
        }
    }

    /// E1: the OAuth app a target names is the one that authorized the
    /// stored tokens. A token of app A, with the app changed to B in
    /// Settings and no new sign-in, keeps naming A, through a refresh too; a
    /// genuine sign-in with B names B. A record from before the app was kept
    /// names one fixed value no recorded app shares.
    ///
    /// H3: it runs in an isolated child (its own data root, vault and
    /// partition database next to a copy of the test binary) and deletes
    /// nothing: the child checks that a legacy Dropbox authorization it
    /// holds outside the test's profile is still there at the end. The
    /// parent reads nothing of the real data root (L9).
    #[test]
    fn a_token_names_the_app_that_authorized_it_not_the_one_configured_now() {
        use super::{OAuth2Manager, OAuthProvider, StoredTokens};
        // The parent reads nothing of the real data root (L9): the child's own
        // root, vault and partition database are checked by
        // `in_isolated_child` before the body runs (K11), and the child
        // checks below that what it protects is still there.
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_token_names_the_app_that_authorized_it_not_the_one_configured_now",
        ) {
            return;
        }
        let root = crate::portable::aeroftp_data_root().unwrap();
        let executable_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert!(root.starts_with(&executable_dir), "{}", root.display());
        let manager = OAuth2Manager::new();
        let profile = "e1-token-app".to_string();
        // A legacy authorization outside the test's profile.
        let legacy_file = OAuth2Manager::token_dir()
            .unwrap()
            .join("oauth2_dropbox.json");
        std::fs::write(&legacy_file, b"{}").unwrap();
        manager
            .store_tokens(
                OAuthProvider::Dropbox,
                "",
                &StoredTokens {
                    access_token: "legacy".to_string(),
                    refresh_token: None,
                    expires_at: None,
                    token_type: "Bearer".to_string(),
                    scopes: vec![],
                },
            )
            .unwrap();
        let tokens = |access: &str| StoredTokens {
            access_token: access.to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_at: Some(chrono::Utc::now().timestamp() + 3600),
            token_type: "Bearer".to_string(),
            scopes: vec![],
        };
        let target = |recorded: Option<String>| {
            crate::cloud_provider_factory::gui_target_identity(
                None,
                crate::providers::ProviderType::Dropbox,
                Some("alice@example"),
                Some(&crate::provider_commands::oauth_identity_client(recorded)),
                &serde_json::Value::Null,
            )
            .unwrap()
        };
        let named = |manager: &OAuth2Manager| {
            target(
                manager
                    .token_client_id(OAuthProvider::Dropbox, &profile)
                    .unwrap(),
            )
        };
        let app_a = target(Some("app-a".into()));
        let app_b = target(Some("app-b".into()));
        assert_ne!(app_a, app_b);

        // Authorized with A; Settings now say B: the target is still A's.
        manager
            .store_tokens_with_client(
                OAuthProvider::Dropbox,
                &profile,
                &tokens("a-1"),
                Some("app-a"),
            )
            .unwrap();
        assert_eq!(named(&manager), app_a);
        // A refresh keeps the app.
        let account = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, &profile);
        let observed = manager
            .load_token_record(OAuthProvider::Dropbox, &profile)
            .unwrap();
        manager
            .persist_refreshed_record(&account, &observed, &tokens("a-2"))
            .unwrap();
        assert_eq!(
            manager
                .load_tokens(OAuthProvider::Dropbox, &profile)
                .unwrap()
                .access_token,
            "a-2"
        );
        assert_eq!(named(&manager), app_a);
        // A genuine sign-in with B names B.
        manager
            .store_tokens_with_client(
                OAuthProvider::Dropbox,
                &profile,
                &tokens("b-1"),
                Some("app-b"),
            )
            .unwrap();
        assert_eq!(named(&manager), app_b);
        // A record from before names no app (the connection then gets an
        // identity of its own, H1 in provider_commands).
        manager
            .store_tokens(OAuthProvider::Dropbox, &profile, &tokens("old"))
            .unwrap();
        assert_eq!(
            manager
                .token_client_id(OAuthProvider::Dropbox, &profile)
                .unwrap(),
            None
        );
        // The authorization outside the test's profile is still there.
        assert!(legacy_file.exists());
        assert_eq!(
            manager
                .load_tokens(OAuthProvider::Dropbox, "")
                .unwrap()
                .access_token,
            "legacy"
        );
    }

    #[test]
    fn legacy_cache_signout_revision_rejects_a_paused_read() {
        use std::sync::{Arc, Barrier};
        let revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = Arc::new(Mutex::new(None));
        let observed = revision.load(std::sync::atomic::Ordering::SeqCst);
        let barrier = Arc::new(Barrier::new(2));
        let deletion = {
            let revision = revision.clone();
            let cache = cache.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                invalidate_memory_tokens(&mut cache.lock().unwrap(), &revision, "account");
                barrier.wait();
            })
        };
        barrier.wait();
        let json = serde_json::to_string(&StoredTokens {
            access_token: "old".into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        })
        .unwrap();
        let mut cache = cache.lock().unwrap();
        assert!(matches!(
            OAuth2Manager::remember_legacy_in_memory(
                &mut cache,
                &revision,
                observed,
                "account".into(),
                &json,
                None
            ),
            Err(ProviderError::TargetChanged)
        ));
        assert!(cache.is_none());
        assert!(OAuth2Manager::remember_legacy_in_memory(
            &mut cache,
            &revision,
            revision.load(std::sync::atomic::Ordering::SeqCst),
            "account".into(),
            &json,
            None
        )
        .is_ok());
        drop(cache);
        deletion.join().unwrap();
    }

    #[test]
    fn legacy_claim_and_signout_coordinate_between_processes() {
        const MODE: &str = "AEROFTP_LEGACY_CLAIM_PROCESS_TEST";
        const TEST: &str =
            "providers::oauth2::tests::legacy_claim_and_signout_coordinate_between_processes";
        fn wait_for(path: &std::path::Path) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while !path.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "barrier timed out: {}",
                    path.display()
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        if let Ok(mode) = std::env::var(MODE) {
            let dir = std::path::PathBuf::from(
                std::env::var_os("AEROFTP_LEGACY_CLAIM_TEST_DIR").unwrap(),
            );
            let path = dir.join("legacy.json");
            if mode == "signout" {
                std::fs::write(dir.join("deleting"), b"").unwrap();
                let _guard = LegacyTokenGuard::acquire(&path).unwrap();
                // The production sign-out holds this same guard through vault,
                // memory and file cleanup. A waiting claimant cannot reappear.
                let _ = std::fs::remove_file(dir.join("destination"));
                let _ = std::fs::remove_file(&path);
                std::fs::write(dir.join("deleted"), b"").unwrap();
            } else {
                with_legacy_token_claim(&Mutex::new(None), &path, |_, claimed| {
                    std::fs::write(dir.join("claimed"), b"").unwrap();
                    wait_for(&dir.join("release"));
                    std::fs::write(dir.join("destination"), b"old authorization").unwrap();
                    if mode == "vault" {
                        claimed.discard()?;
                    } else {
                        drop(claimed);
                    }
                    Ok(())
                })
                .unwrap();
            }
            return;
        }
        for mode in ["memory", "vault"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("legacy.json");
            std::fs::write(&path, b"old authorization").unwrap();
            let spawn = |mode: &str| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                    .env(MODE, mode)
                    .env("AEROFTP_LEGACY_CLAIM_TEST_DIR", dir.path())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            };
            let mut migration = spawn(mode);
            wait_for(&dir.path().join("claimed"));
            let mut deletion = spawn("signout");
            wait_for(&dir.path().join("deleting"));
            let lock = std::fs::OpenOptions::new()
                .write(true)
                .open(path.with_extension("migration.lock"))
                .unwrap();
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            assert!(!dir.path().join("deleted").exists());
            std::fs::write(dir.path().join("release"), b"").unwrap();
            assert!(migration.wait().unwrap().success());
            assert!(deletion.wait().unwrap().success());
            assert!(!path.exists());
            assert!(!dir.path().join("destination").exists());
            assert_eq!(
                std::fs::read_dir(dir.path())
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("legacy.migration-"))
                    .count(),
                0
            );
            // Keep the permanent inode, and prove the crashed/exited owners
            // leave no stale lock that could block another migration/sign-out.
            assert!(lock.try_lock().is_ok());
            lock.unlock().unwrap();
        }
    }

    /// A profile read that adopts the in-memory singleton (a locked vault)
    /// moves it to the profile key, so the profile's sign-out removes it and
    /// no later read of that profile restores the authorization.
    #[test]
    fn a_singleton_adopted_from_memory_is_gone_after_the_profiles_signout() {
        let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Dropbox);
        let account = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "p");
        let mut cache = Some(HashMap::from([(legacy.clone(), "singleton".to_string())]));
        let read = |cache: &mut Option<HashMap<String, String>>| {
            adopt_memory_record(cache.as_mut().unwrap(), &account, &legacy, true, |_| Ok(()))
                .unwrap()
                .map(|json| json.to_string())
        };
        assert_eq!(read(&mut cache).as_deref(), Some("singleton"));
        let map = cache.as_ref().unwrap();
        assert!(!map.contains_key(&legacy), "moved, not copied");
        assert_eq!(map.get(&account).map(String::as_str), Some("singleton"));
        // What `delete_shared_tokens` does to the memory cache for `p`.
        invalidate_memory_tokens(
            &mut cache,
            legacy_revision(OAuthProvider::Dropbox),
            &account,
        );
        assert_eq!(read(&mut cache), None, "signed out for good");

        // A record the decoder refuses is not moved; an empty profile id
        // reads the singleton in place.
        let mut cache = Some(HashMap::from([(legacy.clone(), "corrupt".to_string())]));
        let refused = adopt_memory_record(cache.as_mut().unwrap(), &account, &legacy, true, |_| {
            Err(ProviderError::AuthenticationFailed("corrupt".into()))
        });
        assert!(refused.is_err());
        assert!(cache.as_ref().unwrap().contains_key(&legacy));
        let in_place =
            adopt_memory_record(cache.as_mut().unwrap(), &legacy, &legacy, false, |_| Ok(()))
                .unwrap();
        assert_eq!(in_place.as_deref().map(String::as_str), Some("corrupt"));
    }

    /// A refresh of the legacy singleton whose write was refused kept its
    /// successor pending over the singleton's partition row. A profile read
    /// that finds the singleton adopts that successor, not the stale vault
    /// copy of the predecessor the refresh spent; a successor kept over the
    /// vault is delivered by the existing move instead.
    #[test]
    fn a_partition_singleton_successor_is_what_an_empty_profile_adopts() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_partition_singleton_successor_is_what_an_empty_profile_adopts",
        ) {
            return;
        }
        partition_successor_adoption(true);
    }

    /// The same adoption with the pending rotation kept over the vault: the
    /// existing move delivers the successor to the profile key.
    #[test]
    fn a_vault_singleton_successor_moves_to_the_empty_profile() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_vault_singleton_successor_moves_to_the_empty_profile",
        ) {
            return;
        }
        partition_successor_adoption(false);
    }

    fn partition_successor_adoption(partition_source: bool) {
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let predecessor = record("r-access", "r-refresh");
            let successor = record("s-access", "s-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn,
                &root,
                first,
                &legacy,
                "oauth",
                &predecessor,
            )
            .unwrap();
            store.store(&legacy, &predecessor).unwrap();
            let source = if partition_source {
                PendingSource::Partition(first)
            } else {
                PendingSource::Vault
            };
            file_pending_rotation(
                Some(first),
                &legacy,
                PendingRotation {
                    source,
                    read: Zeroizing::new(predecessor.clone()),
                    record: Zeroizing::new(successor.clone()),
                },
                "test",
            );

            let got = OAuth2Manager::new()
                .load_token_record(OAuthProvider::Box, "p")
                .expect("the singleton's successor is read");
            assert_eq!(
                got.tokens.access_token, "s-access",
                "partition_source={partition_source}"
            );
            if partition_source {
                assert_eq!(
                    stored_row(store, first, &account).as_deref(),
                    Some(successor.as_str()),
                    "the successor moved to the empty profile's row"
                );
                assert_eq!(
                    stored_row(store, first, &legacy),
                    None,
                    "the singleton row is gone"
                );
                assert_ne!(
                    store.get(&legacy).ok().as_deref(),
                    Some(predecessor.as_str()),
                    "the spent predecessor left the vault"
                );
                assert!(
                    !store
                        .get(&account)
                        .map(|value| value.contains(predecessor.as_str()))
                        .unwrap_or(false),
                    "the profile's vault key never held the predecessor"
                );
            } else {
                assert_eq!(
                    store.get(&account).ok().as_deref(),
                    Some(successor.as_str()),
                    "the vault successor moved to the profile key"
                );
                // The partition singleton still held the spent
                // predecessor the vault successor replaced: it is gone,
                // so a second empty profile cannot adopt it.
                assert_eq!(
                    stored_row(store, first, &legacy),
                    None,
                    "the partition predecessor of the vault successor is cleared"
                );
                let second_profile = OAuth2Manager::token_account_key(OAuthProvider::Box, "q");
                if let Ok(got) = OAuth2Manager::new().load_token_record(OAuthProvider::Box, "q") {
                    assert_ne!(
                        got.tokens.access_token, "r-access",
                        "the second empty profile adopted the retired predecessor"
                    );
                }
                assert_eq!(stored_row(store, first, &second_profile), None);
            }
            assert_eq!(pending_rotation_record(Some(first), &legacy), None);
        });
    }

    /// CodeRabbit r4668519015 / r4668533082: a sign-in that stores the
    /// profile's row between the empty read and the adoption's write wins,
    /// the destination write is checked and made in one transaction, so the
    /// loader returns the winner's record, not the kept successor.
    #[test]
    fn a_sign_in_during_singleton_adoption_wins_the_profile_row() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_sign_in_during_singleton_adoption_wins_the_profile_row",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let predecessor = record("r-access", "r-refresh");
            let successor = record("s-access", "s-refresh");
            let winner = record("w-access", "w-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn,
                &root,
                first,
                &legacy,
                "oauth",
                &predecessor,
            )
            .unwrap();
            store.store(&legacy, &predecessor).unwrap();
            file_pending_rotation(
                Some(first),
                &legacy,
                PendingRotation {
                    source: PendingSource::Partition(first),
                    read: Zeroizing::new(predecessor.clone()),
                    record: Zeroizing::new(successor.clone()),
                },
                "test",
            );
            // The other writer lands right after the profile row's empty
            // read: the adoption's insert then loses to it.
            let winner_account = account.clone();
            let winner_row = winner.clone();
            crate::user_partitions::AFTER_ROW_READ.set(Some(Box::new(move || {
                let conn = crate::user_partitions::open_or_init_cli().unwrap();
                let store = crate::credential_store::CredentialStore::from_cache().unwrap();
                let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                crate::user_partitions::set_user_credential_for(
                    &conn,
                    &root,
                    first,
                    &winner_account,
                    "oauth",
                    &winner_row,
                )
                .unwrap();
            })));

            let got = OAuth2Manager::new()
                .load_token_record(OAuthProvider::Box, "p")
                .expect("the winner's record is read");
            assert_eq!(got.tokens.access_token, "w-access");
            assert_eq!(
                stored_row(store, first, &account).as_deref(),
                Some(winner.as_str()),
                "the winner's row is what the profile holds"
            );
        });
    }

    /// CodeRabbit r4668533082: with the journal already settled and gone,
    /// the singleton's partition row still holds the live chain while the
    /// vault keeps the spent predecessor; the row, not the vault, is what
    /// an empty profile adopts.
    #[test]
    fn a_settled_singleton_row_is_what_an_empty_profile_adopts_without_the_journal() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_settled_singleton_row_is_what_an_empty_profile_adopts_without_the_journal",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let predecessor = record("r-access", "r-refresh");
            let successor = record("s-access", "s-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            // The settle's end state: the successor sits in the singleton's
            // row, the spent predecessor still in the vault, no journal.
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, &legacy, "oauth", &successor,
            )
            .unwrap();
            store.store(&legacy, &predecessor).unwrap();

            let got = OAuth2Manager::new()
                .load_token_record(OAuthProvider::Box, "p")
                .expect("the singleton row's chain is read");
            assert_eq!(got.tokens.access_token, "s-access");
            assert_eq!(
                stored_row(store, first, &account).as_deref(),
                Some(successor.as_str()),
                "the row's chain moved to the empty profile's row"
            );
            assert_eq!(stored_row(store, first, &legacy), None);
            assert!(
                store.get(&legacy).is_err(),
                "the vault's spent predecessor left once the row was adopted"
            );

            // Greptile r4673055500: a second empty profile of the same
            // account finds neither the row nor the predecessor in the
            // vault, so it cannot adopt `r-access`.
            let second_account = OAuth2Manager::token_account_key(OAuthProvider::Box, "q");
            if let Ok(got) = OAuth2Manager::new().load_token_record(OAuthProvider::Box, "q") {
                assert_ne!(
                    got.tokens.access_token, "r-access",
                    "the second empty profile adopted the spent predecessor"
                );
            }
            assert_eq!(stored_row(store, first, &second_account), None);
        });
    }

    /// Greptile r4673055500 follow-up: the pending's settle finds the
    /// singleton's row no longer holding the successor it kept, so the
    /// journal is dropped. An import meanwhile replaced that row with its
    /// own chain, while the vault still keeps the spent predecessor: the
    /// load must adopt the row's imported chain, not fall back to the
    /// vault's predecessor.
    #[test]
    fn an_imported_singleton_row_is_adopted_when_the_settle_drops_the_journal() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::an_imported_singleton_row_is_adopted_when_the_settle_drops_the_journal",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let predecessor = record("r-access", "r-refresh");
            let successor = record("s-access", "s-refresh");
            let imported = record("i-access", "i-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            // The row already holds the imported chain, not the pending's
            // predecessor or successor; the vault still holds the
            // predecessor.
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, &legacy, "oauth", &imported,
            )
            .unwrap();
            store.store(&legacy, &predecessor).unwrap();
            file_pending_rotation(
                Some(first),
                &legacy,
                PendingRotation {
                    source: PendingSource::Partition(first),
                    read: Zeroizing::new(predecessor.clone()),
                    record: Zeroizing::new(successor.clone()),
                },
                "test",
            );

            let got = OAuth2Manager::new()
                .load_token_record(OAuthProvider::Box, "p")
                .expect("the imported chain is read");
            assert_eq!(got.tokens.access_token, "i-access");
            assert_eq!(
                stored_row(store, first, &account).as_deref(),
                Some(imported.as_str()),
                "the imported chain moved to the empty profile's row"
            );
            assert_eq!(stored_row(store, first, &legacy), None);
            assert_ne!(
                store.get(&legacy).ok().as_deref(),
                Some(predecessor.as_str()),
                "the spent predecessor left the vault once the row was adopted"
            );
            assert_eq!(pending_rotation_record(Some(first), &legacy), None);
        });
    }

    /// Greptile r10 follow-up: a failed adoption swap whose re-read finds
    /// no row lost to a delete, not to a stored record, returns an error
    /// instead of the successor the profile's row never held. The
    /// singleton's row stays for the next load.
    #[test]
    fn a_deleted_profile_row_during_adoption_is_an_error_with_the_journal() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_deleted_profile_row_during_adoption_is_an_error_with_the_journal",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let predecessor = record("r-access", "r-refresh");
            let successor = record("s-access", "s-refresh");
            let winner = record("w-access", "w-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn,
                &root,
                first,
                &legacy,
                "oauth",
                &predecessor,
            )
            .unwrap();
            store.store(&legacy, &predecessor).unwrap();
            file_pending_rotation(
                Some(first),
                &legacy,
                PendingRotation {
                    source: PendingSource::Partition(first),
                    read: Zeroizing::new(predecessor.clone()),
                    record: Zeroizing::new(successor.clone()),
                },
                "test",
            );
            // The profile's row is still empty at its read; a sign-in
            // stores a record right after it, so the adoption swap loses,
            // and the hook removes that row before the winner re-read.
            let winner_account = account.clone();
            let winner_row = winner.clone();
            crate::user_partitions::AFTER_ROW_READ.set(Some(Box::new(move || {
                let conn = crate::user_partitions::open_or_init_cli().unwrap();
                let store = crate::credential_store::CredentialStore::from_cache().unwrap();
                let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                crate::user_partitions::set_user_credential_for(
                    &conn,
                    &root,
                    first,
                    &winner_account,
                    "oauth",
                    &winner_row,
                )
                .unwrap();
            })));
            let account_key = account.clone();
            before_adoption_winner_read_for_test(move || {
                let conn = crate::user_partitions::open_or_init_cli().unwrap();
                crate::user_partitions::delete_user_credential_for(&conn, first, &account_key)
                    .unwrap();
            });

            let got = OAuth2Manager::new().load_token_record(OAuthProvider::Box, "p");
            assert!(
                got.is_err(),
                "a deleted profile row is an error, not the successor"
            );
            assert_eq!(stored_row(store, first, &account), None);
            assert_eq!(
                stored_row(store, first, &legacy).as_deref(),
                Some(successor.as_str()),
                "the singleton's row is kept for the next load"
            );
        });
    }

    /// The same lost swap on the settled-row arm: no journal, the
    /// singleton's row holds the chain, and the profile's row disappears
    /// between the failed swap and the winner re-read.
    #[test]
    fn a_deleted_profile_row_during_adoption_is_an_error_without_the_journal() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_deleted_profile_row_during_adoption_is_an_error_without_the_journal",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let predecessor = record("r-access", "r-refresh");
            let chain = record("c-access", "c-refresh");
            let winner = record("w-access", "w-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, &legacy, "oauth", &chain,
            )
            .unwrap();
            store.store(&legacy, &predecessor).unwrap();
            let winner_account = account.clone();
            let winner_row = winner.clone();
            crate::user_partitions::AFTER_ROW_READ.set(Some(Box::new(move || {
                let conn = crate::user_partitions::open_or_init_cli().unwrap();
                let store = crate::credential_store::CredentialStore::from_cache().unwrap();
                let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                crate::user_partitions::set_user_credential_for(
                    &conn,
                    &root,
                    first,
                    &winner_account,
                    "oauth",
                    &winner_row,
                )
                .unwrap();
            })));
            let account_key = account.clone();
            before_adoption_winner_read_for_test(move || {
                let conn = crate::user_partitions::open_or_init_cli().unwrap();
                crate::user_partitions::delete_user_credential_for(&conn, first, &account_key)
                    .unwrap();
            });

            let got = OAuth2Manager::new().load_token_record(OAuthProvider::Box, "p");
            assert!(
                got.is_err(),
                "a deleted profile row is an error, not the chain"
            );
            assert_eq!(stored_row(store, first, &account), None);
            assert_eq!(
                stored_row(store, first, &legacy).as_deref(),
                Some(chain.as_str()),
                "the singleton's row is kept for the next load"
            );
        });
    }

    /// CodeRabbit on #1561: a singleton refresh that overlaps a profile read
    /// adopting the same memory record stores its rotated tokens where the
    /// record moved, instead of failing and leaving the profile with the
    /// retired refresh token. A changed record still refuses the refresh.
    #[test]
    fn a_refresh_overlapping_an_adoption_lands_on_the_adopted_record() {
        let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Dropbox);
        let account = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "p");
        let mut map = HashMap::new();
        insert_memory_record(&mut map, &legacy, "before".to_string());
        // The refresh read `before` from the singleton; then the profile read
        // adopted it.
        let read = memory_incarnation(&map, &legacy);
        adopt_memory_record(&mut map, &account, &legacy, true, |_| Ok(())).unwrap();
        assert!(replace_memory_record(
            &mut map, &legacy, read, "before", "rotated"
        ));
        assert_eq!(map.get(&account).map(String::as_str), Some("rotated"));
        assert!(
            !map.contains_key(&legacy),
            "not written back to the singleton"
        );
        // In place, as before.
        let here = memory_incarnation(&map, &account);
        assert!(replace_memory_record(
            &mut map, &account, here, "rotated", "again"
        ));
        assert_eq!(map.get(&account).map(String::as_str), Some("again"));
        // A record changed since the read (a new sign-in) refuses the refresh.
        assert!(!replace_memory_record(
            &mut map, &account, here, "rotated", "late"
        ));
        assert_eq!(map.get(&account).map(String::as_str), Some("again"));
    }

    /// Two adoptions of the same singleton during refreshes that read it: the
    /// first record moves to P, a migration restores another one, which moves
    /// to Q. Each refresh lands where its own record went, and neither takes
    /// the other's destination.
    #[test]
    fn two_adoptions_of_one_singleton_each_keep_their_own_destination() {
        let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Dropbox);
        let p = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "p");
        let q = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "q");
        let mut map = HashMap::new();
        insert_memory_record(&mut map, &legacy, "first".to_string());
        let first = memory_incarnation(&map, &legacy);
        adopt_memory_record(&mut map, &p, &legacy, true, |_| Ok(())).unwrap();
        insert_memory_record(&mut map, &legacy, "second".to_string());
        let second = memory_incarnation(&map, &legacy);
        adopt_memory_record(&mut map, &q, &legacy, true, |_| Ok(())).unwrap();
        assert!(replace_memory_record(
            &mut map,
            &legacy,
            first,
            "first",
            "first-rotated"
        ));
        assert!(replace_memory_record(
            &mut map,
            &legacy,
            second,
            "second",
            "second-rotated"
        ));
        assert_eq!(map.get(&p).map(String::as_str), Some("first-rotated"));
        assert_eq!(map.get(&q).map(String::as_str), Some("second-rotated"));
        assert!(
            map.keys()
                .all(|key| !key.contains("first") && !key.contains("second")),
            "a marker holds no record"
        );
    }

    /// CodeRabbit CLI on the integrated delta of #1561: a refresh reads the
    /// singleton R, P adopts it, a migration restores the same R (the locked
    /// vault keeps the legacy file), and Q adopts that one. The refresh's
    /// tokens go to P, which holds the record it read; Q's copy is another
    /// insertion and stays as it was.
    #[test]
    fn a_refresh_lands_on_the_adoption_of_the_record_it_read_when_an_identical_one_is_restored() {
        let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Dropbox);
        let p = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "p");
        let q = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "q");
        let mut map = HashMap::new();
        insert_memory_record(&mut map, &legacy, "R".to_string());
        let read = memory_incarnation(&map, &legacy);
        adopt_memory_record(&mut map, &p, &legacy, true, |_| Ok(())).unwrap();
        insert_memory_record(&mut map, &legacy, "R".to_string());
        adopt_memory_record(&mut map, &q, &legacy, true, |_| Ok(())).unwrap();
        assert!(replace_memory_record(
            &mut map, &legacy, read, "R", "rotated"
        ));
        assert_eq!(map.get(&p).map(String::as_str), Some("rotated"));
        assert_eq!(map.get(&q).map(String::as_str), Some("R"));
    }

    /// CodeRabbit 4580538002: when profiles P and Q hold the same raw token
    /// record and P is deleted during P's refresh, persistence must fail and
    /// leave Q unchanged because Q was never an adoption destination of P.
    #[test]
    fn a_refresh_for_a_deleted_profile_never_overwrites_another_profile_holding_the_same_record() {
        let p = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "p");
        let q = OAuth2Manager::token_account_key(OAuthProvider::Dropbox, "q");
        let mut cache = Some(HashMap::from([
            (p.clone(), "same-raw-record".to_string()),
            (q.clone(), "same-raw-record".to_string()),
        ]));
        invalidate_memory_tokens(&mut cache, legacy_revision(OAuthProvider::Dropbox), &p);
        let map = cache.as_mut().unwrap();
        assert!(
            !replace_memory_record(map, &p, 0, "same-raw-record", "rotated-by-p"),
            "deleted profile P's refresh must be refused"
        );
        assert_eq!(
            map.get(&q).map(String::as_str),
            Some("same-raw-record"),
            "profile Q must remain unchanged"
        );
    }

    #[test]
    fn legacy_migration_finalizes_before_signout_in_memory_and_vault_paths() {
        use std::sync::{mpsc, Arc, Barrier};
        for vault_available in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("legacy.json");
            std::fs::write(&original, "old authorization").unwrap();
            let cache = Arc::new(Mutex::new(None));
            let vault = Arc::new(Mutex::new(HashMap::<String, String>::new()));
            let claimed_barrier = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let migration = {
                let (cache, vault, original, claimed_barrier, release) = (
                    cache.clone(),
                    vault.clone(),
                    original.clone(),
                    claimed_barrier.clone(),
                    release.clone(),
                );
                std::thread::spawn(move || {
                    with_legacy_token_claim(&cache, &original, |cache, claimed| {
                        claimed_barrier.wait();
                        release.wait();
                        if vault_available {
                            vault
                                .lock()
                                .unwrap()
                                .insert("account".into(), "old authorization".into());
                            claimed.discard()?;
                        } else {
                            cache
                                .get_or_insert_with(HashMap::new)
                                .insert("account".into(), "old authorization".into());
                            // The memory path restores the legacy file for durability.
                            drop(claimed);
                        }
                        Ok(())
                    })
                })
            };
            claimed_barrier.wait();
            // A sign-out cannot complete while a claim is hidden, regardless
            // of which destination the migration will use.
            assert!(cache.try_lock().is_err());
            let (done_tx, done_rx) = mpsc::channel();
            let deletion = {
                let (cache, vault, original) = (cache.clone(), vault.clone(), original.clone());
                std::thread::spawn(move || {
                    let mut cache = cache.lock().unwrap();
                    vault.lock().unwrap().remove("account");
                    *cache = None;
                    let _ = std::fs::remove_file(&original);
                    done_tx.send(()).unwrap();
                })
            };
            assert!(done_rx.try_recv().is_err());
            release.wait();
            migration.join().unwrap().unwrap();
            deletion.join().unwrap();
            done_rx.recv().unwrap();
            assert!(!original.exists());
            assert!(cache.lock().unwrap().is_none());
            assert!(vault.lock().unwrap().is_empty());
            let remaining: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(
                remaining,
                vec![std::ffi::OsString::from("legacy.migration.lock")]
            );
        }
    }

    #[test]
    fn unsupported_file_locks_disable_legacy_migration_without_claiming_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.json");
        std::fs::write(&path, "authorization").unwrap();
        let migrated = std::cell::Cell::new(false);
        let result =
            with_legacy_claim_guard(&Mutex::new(None), &path, LegacyTokenGuard(None), |_, _| {
                migrated.set(true);
                Ok(())
            });
        assert!(matches!(
            result,
            Err(ProviderError::AuthenticationFailed(_))
        ));
        assert!(!migrated.get());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "authorization");
        assert!(crate::user_partitions::file_locks_unavailable(
            &std::io::Error::from(std::io::ErrorKind::Unsupported)
        ));
    }

    #[tokio::test]
    async fn refresh_lease_storage_failure_is_not_reported_as_contention() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let error = match RefreshLease::acquire_in(file.path(), "test").await {
            Err(error) => error,
            Ok(_) => panic!("a non-directory cannot hold a lease"),
        };
        let message = error.to_string();
        assert!(message.contains("lease storage unavailable"));
        assert!(!message.contains("busy"));
    }

    #[test]
    fn signout_purges_multiple_stranded_claims_without_restoring_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        for value in ["A", "B"] {
            std::fs::write(
                original.with_extension(format!("migration-{}", uuid::Uuid::new_v4())),
                value,
            )
            .unwrap();
        }
        assert!(LegacyTokenGuard::acquire(&original).is_err());
        let cache = Mutex::new(Some(HashMap::from([("login".into(), "B".into())])));
        with_legacy_signout(&cache, &original, |tokens| {
            *tokens = None;
            Ok(())
        })
        .unwrap();
        assert!(cache.lock().unwrap().is_none());
        assert!(ClaimedTokenFile::recovery_paths(&original)
            .unwrap()
            .is_empty());
        let _migration = LegacyTokenGuard::acquire(&original).unwrap();
        assert!(!original.exists(), "sign-out must not restore either login");
    }

    // Only the unix tests can play ENOLCK, so the helper shares their cfg.
    #[cfg(unix)]
    fn enolck() -> std::fs::TryLockError {
        std::fs::TryLockError::Error(std::io::Error::from_raw_os_error(libc::ENOLCK))
    }

    fn unsupported_lock() -> std::fs::TryLockError {
        std::fs::TryLockError::Error(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    #[cfg(unix)]
    #[test]
    fn signout_that_sees_enolck_leaves_an_active_migration_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        std::fs::write(&original, "authorization").unwrap();
        // The migrator holds the real lock and its claim, as another process
        // would while the kernel has no lock record left for this sign-out.
        let _migrator = LegacyTokenGuard::acquire(&original).unwrap();
        let claimed = ClaimedTokenFile::claim(&original).unwrap();
        let cache = Mutex::new(Some(HashMap::from([("login".into(), "A".into())])));
        let cleared = std::cell::Cell::new(false);

        let refused =
            LegacyTokenGuard::lock_with(&original, LegacyLockUse::Signout, |_| Err(enolck()))
                .and_then(|guard| {
                    with_legacy_signout_guard(&cache, &original, guard, |tokens| {
                        cleared.set(true);
                        *tokens = None;
                        Ok(())
                    })
                });

        assert!(matches!(refused, Err(ProviderError::Other(_))));
        assert!(!cleared.get(), "nothing may be cleared without the lock");
        assert_eq!(
            std::fs::read_to_string(&claimed.path).unwrap(),
            "authorization"
        );
        assert_eq!(
            cache
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get("login")
                .unwrap(),
            "A"
        );
        // The legacy file alone, before a migrator claims it, is refused too.
        drop(claimed);
        assert!(original.exists());
        assert!(
            LegacyTokenGuard::lock_with(&original, LegacyLockUse::Signout, |_| Err(enolck()))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "authorization");
    }

    /// With nothing on disk at all, ENOLCK still refuses: an empty disk is
    /// one of the states a migrator's recovery passes through.
    #[cfg(unix)]
    #[test]
    fn signout_that_sees_enolck_is_refused_even_with_nothing_left_to_migrate() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        let cache = Mutex::new(Some(HashMap::from([("login".into(), "A".into())])));
        let refused = with_legacy_signout_with(
            &cache,
            &original,
            |_| Err(enolck()),
            |tokens| {
                *tokens = None;
                Ok(())
            },
        );
        let message = match refused {
            Err(ProviderError::Other(message)) => message,
            other => panic!("sign-out must fail closed on ENOLCK: {other:?}"),
        };
        assert!(message.contains("try again"), "{message}");
        assert_eq!(cache.lock().unwrap().as_ref().unwrap()["login"], "A");
    }

    /// The interleaving the review lists, driven through the injectable
    /// try-lock: while sign-out asks for the lock, a migrator holding it
    /// recovers its claim to the legacy name. Sign-out used to look at the
    /// disk after that and could see neither a legacy file nor a claim at the
    /// moment between them; now it refuses on ENOLCK whatever the disk shows,
    /// so the restored authorization and the cache are left to the migrator.
    #[cfg(unix)]
    #[test]
    fn signout_on_enolck_cannot_overtake_a_claim_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        let claim = original.with_extension(format!("migration-{}", uuid::Uuid::new_v4()));
        std::fs::write(&claim, "authorization").unwrap();
        let _migrator = LegacyTokenGuard::lock(&original, LegacyLockUse::Migration).unwrap();
        let cache = Mutex::new(Some(HashMap::from([("login".into(), "A".into())])));
        let cleared = std::cell::Cell::new(false);
        // Each state of the recovery as sign-out may see it: the claim alone,
        // the legacy file alone, and neither (the gap a two-look check missed).
        for step in ["claim", "restored", "empty"] {
            let refused = with_legacy_signout_with(
                &cache,
                &original,
                |_| {
                    match step {
                        "restored" if claim.exists() => std::fs::rename(&claim, &original).unwrap(),
                        "empty" if original.exists() => {
                            std::fs::rename(&original, dir.path().join("held")).unwrap()
                        }
                        _ => {}
                    }
                    Err(enolck())
                },
                |tokens| {
                    cleared.set(true);
                    *tokens = None;
                    Ok(())
                },
            );
            assert!(
                matches!(refused, Err(ProviderError::Other(_))),
                "{step}: {refused:?}"
            );
            assert!(
                !cleared.get(),
                "{step}: nothing may be cleared without the lock"
            );
            assert_eq!(
                cache.lock().unwrap().as_ref().unwrap()["login"],
                "A",
                "{step}"
            );
        }
        // The migrator's authorization survived every refused sign-out.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("held")).unwrap(),
            "authorization"
        );
    }

    /// The whole sign-out of `delete_tokens` refused on ENOLCK takes nothing
    /// away: the partition mirror is removed only after the lock is held, as
    /// are the vault entry and the memory cache, so "nothing was signed out"
    /// is true. With the lock the same call removes them.
    #[cfg(unix)]
    #[test]
    fn a_signout_refused_on_enolck_removes_no_copy_of_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("oauth2_box.json");
        // The legacy files of THIS fixture: the sign-out removes these, next
        // to the lock it holds, and nothing in the app's real token folder.
        std::fs::write(&json_path, "legacy").unwrap();
        std::fs::write(json_path.with_extension("enc"), "legacy").unwrap();
        let account = format!("oauth_box_enolck-{}", uuid::Uuid::new_v4());
        MEMORY_TOKEN_CACHE
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(account.clone(), "{}".into());
        let unmirrored = std::cell::Cell::new(false);
        let refused = OAuth2Manager::delete_shared_tokens(
            OAuthProvider::Box,
            &account,
            &json_path,
            |path| LegacyTokenGuard::lock_with(path, LegacyLockUse::Signout, |_| Err(enolck())),
            || {
                unmirrored.set(true);
                Ok(())
            },
        );
        assert!(
            matches!(&refused, Err(ProviderError::Other(message)) if message.contains("nothing was signed out")),
            "{refused:?}"
        );
        assert!(!unmirrored.get(), "the partition mirror stays");
        let cached = |account: &str| {
            MEMORY_TOKEN_CACHE
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|map| map.contains_key(account))
        };
        assert!(cached(&account), "the memory cache stays");
        assert!(
            json_path.exists() && json_path.with_extension("enc").exists(),
            "the legacy files stay"
        );

        OAuth2Manager::delete_shared_tokens(
            OAuthProvider::Box,
            &account,
            &json_path,
            LegacyTokenGuard::acquire_for_signout,
            || {
                unmirrored.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(unmirrored.get());
        assert!(!cached(&account));
        assert!(
            !json_path.exists() && !json_path.with_extension("enc").exists(),
            "the fixture's legacy files are the ones removed"
        );
    }

    /// CodeRabbit 4661192950: a sign-out refused on ENOLCK removes nothing,
    /// so the pending rotation it would have dropped stays filed. The next
    /// settle writes the kept record over the one the refresh read, and a
    /// later sign-out goes through and drops nothing left.
    #[cfg(unix)]
    #[test]
    fn a_pending_rotation_survives_a_signout_refused_on_enolck() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_pending_rotation_survives_a_signout_refused_on_enolck",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("enolck-pending-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("enolck-pending-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let owner = partitions::cli_get_active_user(&store)
            .expect("active user")
            .expect("an account")
            .id;
        let manager = OAuth2Manager::new();
        let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "enolck-pending");
        let record = |refresh: &str| {
            serde_json::json!({
                "access_token": format!("access-{refresh}"),
                "refresh_token": refresh,
                "expires_at": null, "token_type": "Bearer", "scopes": [],
                "owner_family": "v1:enolck-pending",
            })
            .to_string()
        };
        let read = record("r-refresh");
        let successor = record("s-refresh");
        store.store(&account, &read).expect("the vault's token");
        file_pending_rotation(
            Some(owner),
            &account,
            PendingRotation {
                source: PendingSource::Vault,
                read: Zeroizing::new(read.clone()),
                record: Zeroizing::new(successor.clone()),
            },
            "test",
        );

        force_signout_enolck_for_test(true);
        let refused = manager.delete_tokens(OAuthProvider::Box, "enolck-pending");
        force_signout_enolck_for_test(false);
        assert!(
            matches!(&refused, Err(ProviderError::Other(message)) if message.contains("nothing was signed out")),
            "{refused:?}"
        );
        assert_eq!(
            pending_rotation_record(Some(owner), &account).as_deref(),
            Some(successor.as_str()),
            "the pending rotation stays filed"
        );
        assert_eq!(
            store.get(&account).unwrap(),
            read,
            "the record the refresh read stays"
        );

        // The reconnect `get_valid_token` runs settles the pending record
        // itself, then the read returns it.
        let loaded = valid_token(&manager, "enolck-pending")
            .expect("the reconnect settles the pending record");
        assert_eq!(loaded, "access-s-refresh");
        assert_eq!(pending_rotation_record(Some(owner), &account), None);

        manager
            .delete_tokens(OAuthProvider::Box, "enolck-pending")
            .expect("the sign-out goes through");
        assert_eq!(pending_rotation_record(Some(owner), &account), None);
        assert!(
            store.get(&account).is_err(),
            "the vault no longer holds the key"
        );
    }

    /// The partition copy goes first, under the lock, and a failure to remove
    /// it (here a refused SQLite delete) fails the sign-out before the vault,
    /// the memory cache or the legacy files are touched.
    #[test]
    fn a_partition_delete_that_fails_stops_the_signout_before_any_other_copy() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("oauth2_box.json");
        std::fs::write(&json_path, "legacy").unwrap();
        let claim = json_path.with_extension(format!("migration-{}", uuid::Uuid::new_v4()));
        std::fs::write(&claim, "stranded").unwrap();
        let account = format!("oauth_box_partition-{}", uuid::Uuid::new_v4());
        MEMORY_TOKEN_CACHE
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(account.clone(), "{}".into());
        let failed = OAuth2Manager::delete_shared_tokens(
            OAuthProvider::Box,
            &account,
            &json_path,
            LegacyTokenGuard::acquire_for_signout,
            || {
                Err(ProviderError::Other(
                    "Failed to delete tokens: Delete user credential: database is locked".into(),
                ))
            },
        );
        assert!(failed.is_err(), "{failed:?}");
        assert!(MEMORY_TOKEN_CACHE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|map| map.contains_key(&account)));
        assert!(json_path.exists(), "the legacy file stays");
        assert!(
            claim.exists(),
            "a recovery claim is purged only after the partition copy is gone"
        );
        MEMORY_TOKEN_CACHE
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .remove(&account);
    }

    /// A vault with two accounts, each signed in to Box under the same
    /// profile id: the first is the legacy owner (vault and partition), the
    /// second holds its token in its partition only. Runs `body` with the
    /// store, the two account ids and the token account key, then restores
    /// the environment. For a test that runs in its own process.
    fn with_two_box_accounts(
        body: impl FnOnce(&crate::credential_store::CredentialStore, i64, i64, &str),
    ) {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("signout-two-users-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("signout-two-users-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account")
            .id;
        for (user, token) in [(first, "first-token"), (second, "second-token")] {
            OAuth2Manager::new()
                .with_credential_user(Some(user))
                .store_tokens(
                    OAuthProvider::Box,
                    "shared-profile",
                    &StoredTokens {
                        access_token: token.into(),
                        refresh_token: None,
                        expires_at: None,
                        token_type: "Bearer".into(),
                        scopes: vec![],
                    },
                )
                .expect("sign the account in");
        }
        let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "shared-profile");
        body(&store, first, second, &account);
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

    /// The partition rows of `user` for `account`, read from the database.
    fn partition_rows(user: i64, account: &str) -> i64 {
        crate::user_partitions::open_or_init_cli()
            .expect("partition DB")
            .query_row(
                "SELECT COUNT(*) FROM user_credentials WHERE user_id = ?1 AND credential_id = ?2",
                rusqlite::params![user, account],
                |row| row.get(0),
            )
            .expect("count rows")
    }

    /// Sign the active (first) account out of Box while the second account
    /// is activated at `step`: only the first account's partition row goes,
    /// and the second account's token, under the same profile id, stays.
    fn signout_with_a_switch_at(step: &'static str) {
        with_two_box_accounts(|_store, first, second, account| {
            assert_eq!(partition_rows(first, account), 1);
            assert_eq!(partition_rows(second, account), 1);
            let json_path = OAuth2Manager::token_dir().unwrap().join("oauth2_box.json");
            // For the lock wait: another holder of the sign-out lock, which
            // the hook releases as it switches the account.
            let holder = (step == "lock-wait").then(|| {
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(json_path.with_extension("migration.lock"))
                    .unwrap();
                file.try_lock().expect("hold the sign-out lock");
                file
            });
            let switch_conn = crate::user_partitions::open_or_init_cli().unwrap();
            on_signout_step_for_test(step, move || {
                crate::user_partitions::set_active_user(&switch_conn, second)
                    .expect("switch to the second account");
                // Unlocked before the close: a child another thread spawns
                // keeps a copy of the descriptor, and of its lock, until it
                // execs.
                if let Some(holder) = holder {
                    let _ = holder.unlock();
                }
            });
            OAuth2Manager::new()
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("sign-out");
            assert_eq!(
                crate::user_partitions::open_or_init_cli()
                    .and_then(|conn| crate::user_partitions::get_active_user(&conn))
                    .unwrap()
                    .map(|user| user.id),
                Some(second),
                "the switch happened at {step}"
            );
            assert_eq!(partition_rows(first, account), 0, "the captured row goes");
            assert_eq!(partition_rows(second, account), 1, "the other row stays");
            let other = OAuth2Manager::new()
                .with_credential_user(Some(second))
                .load_tokens(OAuthProvider::Box, "shared-profile")
                .expect("the second account is still signed in");
            assert_eq!(other.access_token, "second-token");
        });
    }

    thread_local! {
        static BEFORE_TOKEN_MIRROR: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Runs `hook` once, on this thread, between the vault write of a new
    /// authorization and its partition copy.
    fn before_next_token_mirror(hook: impl FnOnce() + 'static) {
        BEFORE_TOKEN_MIRROR.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_token_mirror() {
        if let Some(hook) = BEFORE_TOKEN_MIRROR.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// A new authorization whose account cannot be read is refused before
    /// any write: taken for no account, the legacy singleton would be
    /// written in the shared vault for whichever account is active, and the
    /// legacy owner would read it as its own. Both accounts' tokens stay.
    #[test]
    fn a_sign_in_whose_account_cannot_be_read_writes_nothing() {
        use std::sync::atomic::Ordering::SeqCst;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_sign_in_whose_account_cannot_be_read_writes_nothing",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, _account| {
            let tokens = |token: &str| StoredTokens {
                access_token: token.into(),
                refresh_token: None,
                expires_at: None,
                token_type: "Bearer".into(),
                scopes: vec![],
            };
            let singleton = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            for (user, token) in [(first, "owners-singleton"), (second, "seconds-singleton")] {
                OAuth2Manager::new()
                    .with_credential_user(Some(user))
                    .store_tokens(OAuthProvider::Box, "", &tokens(token))
                    .expect("sign the account in");
            }
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, second).unwrap();
            let vault_before = store.get(&singleton).expect("the owner's singleton");
            let loaded = |user: i64| {
                OAuth2Manager::new()
                    .with_credential_user(Some(user))
                    .load_tokens(OAuthProvider::Box, "")
                    .map(|tokens| tokens.access_token.clone())
                    .ok()
            };
            assert_eq!(loaded(second).as_deref(), Some("seconds-singleton"));

            crate::user_partitions::ACCOUNT_LOOKUP_FAILS.store(true, SeqCst);
            let stored = OAuth2Manager::new().store_tokens(OAuthProvider::Box, "", &tokens("new"));
            crate::user_partitions::ACCOUNT_LOOKUP_FAILS.store(false, SeqCst);
            assert!(
                matches!(&stored, Err(ProviderError::Other(e)) if e.contains("Failed to resolve token owner")),
                "{stored:?}"
            );
            assert_eq!(
                store.get(&singleton).unwrap(),
                vault_before,
                "vault unchanged"
            );
            assert_eq!(loaded(first).as_deref(), Some("owners-singleton"));
            assert_eq!(loaded(second).as_deref(), Some("seconds-singleton"));
        });
    }

    /// A new authorization of the legacy owner, the account active when it is
    /// stored and none bound: a switch to another account between the vault
    /// write and the partition copy leaves the copy with the account the
    /// vault write was made for, and none in the account switched to.
    #[test]
    fn a_switch_between_the_vault_write_and_the_mirror_keeps_one_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_switch_between_the_vault_write_and_the_mirror_keeps_one_account",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, _account| {
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "switched-profile");
            let switch_conn = crate::user_partitions::open_or_init_cli().unwrap();
            before_next_token_mirror(move || {
                crate::user_partitions::set_active_user(&switch_conn, second)
                    .expect("switch to the second account");
            });
            OAuth2Manager::new()
                .store_tokens(
                    OAuthProvider::Box,
                    "switched-profile",
                    &StoredTokens {
                        access_token: "first-new-token".into(),
                        refresh_token: None,
                        expires_at: None,
                        token_type: "Bearer".into(),
                        scopes: vec![],
                    },
                )
                .expect("the sign-in is stored");
            assert!(
                BEFORE_TOKEN_MIRROR.with(|slot| slot.borrow().is_none()),
                "the switch ran"
            );
            assert_eq!(
                partition_rows(second, &account),
                0,
                "the account switched to gets no copy"
            );
            assert_eq!(
                partition_rows(first, &account),
                1,
                "the account the vault write was made for gets it"
            );
            assert!(store.get(&account).is_ok(), "the vault copy stays");
        });
    }

    #[test]
    fn a_switch_after_the_signout_resolves_its_account_deletes_only_that_row() {
        if crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_switch_after_the_signout_resolves_its_account_deletes_only_that_row",
        ) {
            signout_with_a_switch_at("resolved");
        }
    }

    #[test]
    fn a_switch_during_the_signout_lock_wait_deletes_only_the_captured_row() {
        if crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_switch_during_the_signout_lock_wait_deletes_only_the_captured_row",
        ) {
            signout_with_a_switch_at("lock-wait");
        }
    }

    /// Through the production `delete_tokens`, the partition delete itself
    /// fails in SQLite (a trigger aborts every delete of `user_credentials`).
    /// A recovery claim hard-linked to the legacy file is on disk. Nothing
    /// is signed out: the partition row, the vault entry, the claim and the
    /// legacy file and its content all stay. Once SQLite deletes again, the
    /// retry removes every copy.
    #[test]
    fn a_forced_sqlite_failure_of_the_partition_delete_keeps_every_copy() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_forced_sqlite_failure_of_the_partition_delete_keeps_every_copy",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, account| {
            let json_path = OAuth2Manager::token_dir().unwrap().join("oauth2_box.json");
            std::fs::write(&json_path, "legacy-token-file").unwrap();
            let claim = json_path.with_extension(format!("migration-{}", uuid::Uuid::new_v4()));
            std::fs::hard_link(&json_path, &claim).expect("hard-link the claim");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER refuse_credential_delete BEFORE DELETE ON user_credentials
                 BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
            )
            .unwrap();

            let refused = OAuth2Manager::new().delete_tokens(OAuthProvider::Box, "shared-profile");
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(partition_rows(first, account), 1, "the partition row stays");
            assert!(
                store.get(account).is_ok_and(|value| !value.is_empty()),
                "the vault entry stays"
            );
            assert!(claim.exists(), "the claim stays");
            assert_eq!(
                std::fs::read_to_string(&json_path).unwrap(),
                "legacy-token-file",
                "the legacy file and its content stay"
            );
            assert_eq!(
                std::fs::read_to_string(&claim).unwrap(),
                "legacy-token-file"
            );

            conn.execute_batch("DROP TRIGGER refuse_credential_delete;")
                .unwrap();
            OAuth2Manager::new()
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("the retry signs out");
            assert_eq!(partition_rows(first, account), 0);
            assert!(store.get(account).is_err());
            assert!(!json_path.exists());
            assert!(!claim.exists(), "the claim is purged with the rest");
        });
    }

    /// While profile tags are pending after a restore, an account other than
    /// the legacy owner whose row is an unstamped copy of the vault's token
    /// loads no token at all, as every other reader of a private row reads it:
    /// never the owner's. Its own sign-in stamps the row, which then loads.
    #[test]
    fn a_withheld_row_loads_no_token_for_another_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_withheld_row_loads_no_token_for_another_account",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let owners = store.get(account).unwrap();
            assert!(owners.contains("first-token"), "the vault is the owner's");
            crate::user_partitions::set_user_credential_for(
                &conn, &root, second, account, "oauth", &owners,
            )
            .unwrap();
            conn.execute(
                "INSERT INTO global_state(key, value, updated_at)
                 VALUES ('profile_tags_pending_' || ?1, '1', 0)",
                rusqlite::params![first],
            )
            .unwrap();
            conn.execute(
                "DELETE FROM global_state WHERE key = 'private_tokens_aligned_' || ?1",
                rusqlite::params![second],
            )
            .unwrap();
            let load = || {
                OAuth2Manager::new()
                    .with_credential_user(Some(second))
                    .load_token_record(OAuthProvider::Box, "shared-profile")
                    .map(|record| record.tokens.access_token.clone())
            };
            let withheld = load();
            assert!(
                matches!(withheld, Err(ProviderError::AuthenticationFailed(_))),
                "{withheld:?}"
            );
            OAuth2Manager::new()
                .with_credential_user(Some(second))
                .store_tokens(
                    OAuthProvider::Box,
                    "shared-profile",
                    &StoredTokens {
                        access_token: "second-new".into(),
                        refresh_token: None,
                        expires_at: None,
                        token_type: "Bearer".into(),
                        scopes: vec![],
                    },
                )
                .unwrap();
            assert_eq!(load().unwrap(), "second-new");
        });
    }

    /// The restore's wait over `second`'s rows: profile tags pending for
    /// `first`, `second` not aligned. A row of `second` that is an unstamped
    /// copy of the vault's value reads as withheld while it lasts.
    fn set_restore_wait(conn: &rusqlite::Connection, first: i64, second: i64) {
        conn.execute(
            "INSERT OR REPLACE INTO global_state(key, value, updated_at)
             VALUES ('profile_tags_pending_' || ?1, '1', 0)",
            rusqlite::params![first],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM global_state WHERE key = 'private_tokens_aligned_' || ?1",
            rusqlite::params![second],
        )
        .unwrap();
    }

    /// Box tokens with `access` and `refresh`, never expiring.
    fn box_tokens(access: &str, refresh: &str) -> StoredTokens {
        StoredTokens {
            access_token: access.into(),
            refresh_token: Some(refresh.into()),
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        }
    }

    /// The restore's wait over: no profile tags pending for `first`, and
    /// `second` aligned, so its rows read as stored.
    fn end_restore_wait(conn: &rusqlite::Connection, first: i64, second: i64) {
        conn.execute(
            "DELETE FROM global_state WHERE key = 'profile_tags_pending_' || ?1",
            rusqlite::params![first],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO global_state(key, value, updated_at)
             VALUES ('private_tokens_aligned_' || ?1, '1', 0)",
            rusqlite::params![second],
        )
        .unwrap();
    }

    /// The access token [`OAuth2Manager::get_valid_token`] gives for the Box
    /// profile `profile_id`: no exchange is made for a token that has not
    /// expired.
    fn valid_token(manager: &OAuth2Manager, profile_id: &str) -> Result<String, ProviderError> {
        let config = OAuthConfig::box_cloud("client", "secret").with_profile_id(profile_id);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(manager.get_valid_token(&config))
            .map(|token| secrecy::ExposeSecret::expose_secret(&token).to_string())
    }

    /// `user`'s row of `account`, as stored.
    fn stored_row(
        store: &crate::credential_store::CredentialStore,
        user: i64,
        account: &str,
    ) -> Option<String> {
        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
        crate::user_partitions::get_user_credential_for(
            &crate::user_partitions::open_or_init_cli().unwrap(),
            &root,
            user,
            account,
        )
        .unwrap()
        .map(|value| value.to_string())
    }

    /// In [`with_two_box_accounts`]: `second`'s row made an unstamped copy of
    /// the vault's token, read by a refresh while readable, then withheld by
    /// a restore's wait, and the refresh's rotation (`new-access`,
    /// `new-refresh`) refused over it, reported as a connection that changed.
    /// The record the refresh read.
    fn a_rotation_refused_over_a_withheld_row(
        store: &crate::credential_store::CredentialStore,
        first: i64,
        second: i64,
        account: &str,
    ) -> String {
        let conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
        let owners = store.get(account).expect("the owner's token");
        crate::user_partitions::set_user_credential_for(
            &conn, &root, second, account, "oauth", &owners,
        )
        .unwrap();
        let manager = OAuth2Manager::new().with_credential_user(Some(second));
        let observed = manager
            .load_token_record(OAuthProvider::Box, "shared-profile")
            .expect("read while readable");
        assert!(
            matches!(observed.source, TokenSource::Partition(user) if user == second),
            "read from the account's row"
        );
        set_restore_wait(&conn, first, second);
        let persisted = manager.persist_refreshed_record(
            account,
            &observed,
            &box_tokens("new-access", "new-refresh"),
        );
        assert!(
            matches!(persisted, Err(ProviderError::TargetChanged)),
            "{persisted:?}"
        );
        assert_eq!(
            stored_row(store, second, account).as_deref(),
            Some(owners.as_str()),
            "the withheld row is not written"
        );
        owners
    }

    /// N2, the row still holds what the refresh read: a rotation refused over
    /// a withheld row is kept, and once the row is readable again the next
    /// read writes it and uses it, with no exchange of the refresh token the
    /// provider already retired.
    #[test]
    fn a_rotation_refused_over_a_withheld_row_is_written_once_the_row_is_readable() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_rotation_refused_over_a_withheld_row_is_written_once_the_row_is_readable",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            a_rotation_refused_over_a_withheld_row(store, first, second, account);
            assert!(
                pending_rotation_record(Some(second), account)
                    .is_some_and(|record| record.contains("new-refresh")),
                "the rotation is kept"
            );
            end_restore_wait(
                &crate::user_partitions::open_or_init_cli().unwrap(),
                first,
                second,
            );
            let token = valid_token(
                &OAuth2Manager::new().with_credential_user(Some(second)),
                "shared-profile",
            );
            assert_eq!(
                token.ok().as_deref(),
                Some("new-access"),
                "the kept rotation is the token used"
            );
            assert!(
                stored_row(store, second, account).is_some_and(|row| row.contains("new-refresh")),
                "and it is saved"
            );
            assert_eq!(pending_rotation_record(Some(second), account), None);
        });
    }

    /// N2, the row is still withheld: the kept rotation stays, and the read
    /// stops as the refresh did, with no exchange and the row unwritten.
    #[test]
    fn a_rotation_kept_over_a_still_withheld_row_makes_no_refresh() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_rotation_kept_over_a_still_withheld_row_makes_no_refresh",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            let owners = a_rotation_refused_over_a_withheld_row(store, first, second, account);
            let token = valid_token(
                &OAuth2Manager::new().with_credential_user(Some(second)),
                "shared-profile",
            );
            assert!(
                matches!(token, Err(ProviderError::TargetChanged)),
                "{token:?}"
            );
            assert!(
                pending_rotation_record(Some(second), account)
                    .is_some_and(|record| record.contains("new-refresh")),
                "the rotation stays kept"
            );
            assert_eq!(
                stored_row(store, second, account).as_deref(),
                Some(owners.as_str())
            );
        });
    }

    /// N2, the row changed since (another writer replaced it): the kept
    /// rotation is dropped, and the read returns what the row holds now.
    #[test]
    fn a_rotation_kept_over_a_row_changed_since_is_dropped() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_rotation_kept_over_a_row_changed_since_is_dropped",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            a_rotation_refused_over_a_withheld_row(store, first, second, account);
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let replaced = serde_json::json!({
                "access_token": "other-access", "refresh_token": "other-refresh",
                "expires_at": null, "token_type": "Bearer", "scopes": [],
                "owner_family": "v1:other-writer",
            })
            .to_string();
            crate::user_partitions::set_user_credential_for(
                &conn, &root, second, account, "oauth", &replaced,
            )
            .unwrap();
            end_restore_wait(&conn, first, second);
            let token = valid_token(
                &OAuth2Manager::new().with_credential_user(Some(second)),
                "shared-profile",
            );
            assert_eq!(token.ok().as_deref(), Some("other-access"));
            assert_eq!(
                pending_rotation_record(Some(second), account),
                None,
                "the kept rotation is dropped"
            );
            assert_eq!(
                stored_row(store, second, account).as_deref(),
                Some(replaced.as_str())
            );
        });
    }

    /// N2, a sibling refusal: the account the refresh read for is no longer
    /// the active one when its write comes (a switch during the exchange).
    /// The rotation is kept for that account, not for the one active now,
    /// and written once it is active again.
    #[test]
    fn a_rotation_refused_after_an_account_switch_is_written_on_the_return() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_rotation_refused_after_an_account_switch_is_written_on_the_return",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, second).unwrap();
            let manager = OAuth2Manager::new();
            let observed = manager
                .load_token_record(OAuthProvider::Box, "shared-profile")
                .expect("read for the active account");
            assert!(
                matches!(observed.source, TokenSource::Partition(user) if user == second),
                "read from the active account's row"
            );
            crate::user_partitions::set_active_user(&conn, first).unwrap();
            let persisted = manager.persist_refreshed_record(
                account,
                &observed,
                &box_tokens("new-access", "new-refresh"),
            );
            assert!(
                matches!(persisted, Err(ProviderError::TargetChanged)),
                "{persisted:?}"
            );
            assert!(
                pending_rotation_record(Some(second), account)
                    .is_some_and(|record| record.contains("new-refresh")),
                "kept for the account the refresh read for"
            );
            assert_eq!(pending_rotation_record(Some(first), account), None);
            crate::user_partitions::set_active_user(&conn, second).unwrap();
            let token = valid_token(&OAuth2Manager::new(), "shared-profile");
            assert_eq!(token.ok().as_deref(), Some("new-access"));
            assert!(
                stored_row(store, second, account).is_some_and(|row| row.contains("new-refresh")),
                "saved in that account's row"
            );
        });
    }

    /// N2, a new sign-in of the key drops the kept rotation, and so does a
    /// sign-out: neither leaves a chain for the next read to write back.
    #[test]
    fn a_new_sign_in_or_a_sign_out_drops_a_kept_rotation() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_new_sign_in_or_a_sign_out_drops_a_kept_rotation",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            let owners = a_rotation_refused_over_a_withheld_row(store, first, second, account);
            let manager = OAuth2Manager::new().with_credential_user(Some(second));
            manager
                .store_tokens(
                    OAuthProvider::Box,
                    "shared-profile",
                    &box_tokens("signed-in", "signed-in-refresh"),
                )
                .expect("a new sign-in");
            assert_eq!(
                pending_rotation_record(Some(second), account),
                None,
                "a new sign-in drops it"
            );
            file_pending_rotation(
                Some(second),
                account,
                PendingRotation {
                    source: PendingSource::Partition(second),
                    read: Zeroizing::new(owners),
                    record: Zeroizing::new("kept".into()),
                },
                "test",
            );
            manager
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("a sign-out");
            assert_eq!(
                pending_rotation_record(Some(second), account),
                Some("kept".into()),
                "a sign-out drops only the rotation filed for the record it read"
            );
            manager
                .store_tokens(
                    OAuthProvider::Box,
                    "shared-profile",
                    &box_tokens("signed-in", "signed-in-refresh"),
                )
                .expect("signed in again");
            let stored = crate::user_partitions::resolve_credential_for_user(
                store,
                second,
                &OAuth2Manager::token_account_key(OAuthProvider::Box, "shared-profile"),
            )
            .expect("read")
            .expect("the signed-in record");
            file_pending_rotation(
                Some(second),
                account,
                PendingRotation {
                    source: PendingSource::Partition(second),
                    read: stored,
                    record: Zeroizing::new("matches".into()),
                },
                "test",
            );
            manager
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("a sign-out of the record just read");
            assert_eq!(
                pending_rotation_record(Some(second), account),
                None,
                "a sign-out drops the rotation filed for the record it removed"
            );
        });
    }

    /// R7-6 (a), as round 9 restated it: a sign-out whose delete fails keeps
    /// every copy AND the kept rotation, still the live chain of the
    /// credential that remains; the next read settles it back over the row.
    /// A sign-out that succeeds drops the rotation only while it was filed
    /// for the record removed, at both sites: the account's own row (a
    /// non-owner) and the legacy owner's cleanup, whose first fallible step
    /// is the partition copy.
    #[test]
    fn a_sign_out_whose_delete_fails_keeps_the_live_rotation() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_sign_out_whose_delete_fails_keeps_the_live_rotation",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let rotation = serde_json::json!({
                "access_token": "kept-access", "refresh_token": "kept-refresh",
                "expires_at": null, "token_type": "Bearer", "scopes": [],
                "owner_family": "v1:kept-rotation",
            })
            .to_string();
            let refuse_deletes = |on: bool| {
                conn.execute_batch(if on {
                    "CREATE TRIGGER refuse_credential_delete BEFORE DELETE ON user_credentials
                     BEGIN SELECT RAISE(ABORT, 'delete refused for the test'); END;"
                } else {
                    "DROP TRIGGER refuse_credential_delete;"
                })
                .unwrap();
            };

            // The non-owner: its row is the only copy.
            let row = stored_row(store, second, account).expect("the account's row");
            file_pending_rotation(
                Some(second),
                account,
                PendingRotation {
                    source: PendingSource::Partition(second),
                    read: Zeroizing::new(row.clone()),
                    record: Zeroizing::new(rotation.clone()),
                },
                "test",
            );
            refuse_deletes(true);
            let manager = OAuth2Manager::new().with_credential_user(Some(second));
            assert!(manager
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .is_err());
            refuse_deletes(false);
            assert!(
                pending_rotation_record(Some(second), account).is_some(),
                "a failed sign-out keeps the live rotation"
            );
            // The next read settles it over the row that stayed: the live
            // chain, not the consumed predecessor.
            let _ = valid_token(&manager, "shared-profile");
            assert!(
                stored_row(store, second, account).is_some_and(|row| row.contains("kept-refresh")),
                "the kept rotation is written back"
            );
            assert_eq!(pending_rotation_record(Some(second), account), None);

            // A sign-out that goes through drops the rotation of the record
            // it removed.
            file_pending_rotation(
                Some(second),
                account,
                PendingRotation {
                    source: PendingSource::Partition(second),
                    read: Zeroizing::new(
                        stored_row(store, second, account).expect("the row after the settle"),
                    ),
                    record: Zeroizing::new(rotation.clone()),
                },
                "test",
            );
            OAuth2Manager::new()
                .with_credential_user(Some(second))
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("the sign-out");
            assert_eq!(
                pending_rotation_record(Some(second), account),
                None,
                "a successful sign-out drops the rotation of the record it removed"
            );

            // The legacy owner: a partition copy to remove first.
            OAuth2Manager::new()
                .with_credential_user(Some(first))
                .store_tokens(
                    OAuthProvider::Box,
                    "shared-profile",
                    &box_tokens("owner-token", "owner-refresh"),
                )
                .expect("sign the owner back in");
            let vault = store.get(account).expect("the owner's token");
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, account, "oauth", &vault,
            )
            .unwrap();
            file_pending_rotation(
                Some(first),
                account,
                PendingRotation {
                    source: PendingSource::Vault,
                    read: Zeroizing::new(vault.clone()),
                    record: Zeroizing::new(rotation.clone()),
                },
                "test",
            );
            refuse_deletes(true);
            let manager = OAuth2Manager::new().with_credential_user(Some(first));
            assert!(manager
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .is_err());
            refuse_deletes(false);
            assert!(
                pending_rotation_record(Some(first), account).is_some(),
                "a failed sign-out of the legacy owner keeps it too"
            );
            let _ = valid_token(&manager, "shared-profile");
            assert!(
                store
                    .get(account)
                    .is_ok_and(|value| value.contains("kept-refresh")),
                "the kept rotation is written back to the vault"
            );
            assert_eq!(pending_rotation_record(Some(first), account), None);

            // A sign-out that goes through drops the rotation of the vault
            // record it removed.
            file_pending_rotation(
                Some(first),
                account,
                PendingRotation {
                    source: PendingSource::Vault,
                    read: Zeroizing::new(store.get(account).expect("the vault token")),
                    record: Zeroizing::new(rotation.clone()),
                },
                "test",
            );
            OAuth2Manager::new()
                .with_credential_user(Some(first))
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("the sign-out");
            assert_eq!(
                pending_rotation_record(Some(first), account),
                None,
                "the successful sign-out drops it"
            );
        });
    }

    /// A rotation filed for a credential stored AFTER the sign-out's delete
    /// is another chain's: the sign-out that removed the old record must not
    /// drop it. Red while the final drop takes any pending entry.
    #[test]
    fn a_sign_out_keeps_a_rotation_filed_for_a_later_credential() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_sign_out_keeps_a_rotation_filed_for_a_later_credential",
        ) {
            return;
        }
        with_two_box_accounts(|_store, first, _second, account| {
            let rotation = serde_json::json!({
                "access_token": "later-access", "refresh_token": "later-refresh",
                "expires_at": null, "token_type": "Bearer", "scopes": [],
                "owner_family": "v1:later-credential",
            })
            .to_string();
            // The pending was filed for a record that is NOT the one the
            // vault holds: a credential stored after the deletion began.
            file_pending_rotation(
                Some(first),
                account,
                PendingRotation {
                    source: PendingSource::Vault,
                    read: Zeroizing::new("the-later-credential".to_string()),
                    record: Zeroizing::new(rotation.clone()),
                },
                "test",
            );
            OAuth2Manager::new()
                .with_credential_user(Some(first))
                .delete_tokens(OAuthProvider::Box, "shared-profile")
                .expect("the sign-out");
            assert!(
                pending_rotation_record(Some(first), account)
                    .is_some_and(|record| record.contains("later-refresh")),
                "the successor of another chain stays"
            );
        });
    }

    /// R8-2: a rotation a refresh keeps while a sign-out's delete is running
    /// does not outlive the sign-out, at both sites. The test holds the
    /// database's write lock, so each delete waits; a rotation filed for the
    /// record the sign-out read, while it waits, is dropped once the delete
    /// goes through, because its `read` is the removed record's.
    #[test]
    fn a_rotation_kept_while_a_sign_out_deletes_does_not_outlive_it() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_rotation_kept_while_a_sign_out_deletes_does_not_outlive_it",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, second, account| {
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let rotation = serde_json::json!({
                "access_token": "kept-access", "refresh_token": "kept-refresh",
                "expires_at": null, "token_type": "Bearer", "scopes": [],
                "owner_family": "v1:kept-rotation",
            })
            .to_string();
            let race = |user: i64, source: &dyn Fn() -> PendingSource, read: &str| {
                let kept = || PendingRotation {
                    source: source(),
                    read: Zeroizing::new(read.to_string()),
                    record: Zeroizing::new(rotation.clone()),
                };
                file_pending_rotation(Some(user), account, kept(), "test");
                let mut holder = crate::user_partitions::open_or_init_cli().unwrap();
                let write_lock = holder
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                std::thread::scope(|scope| {
                    let signing_out = scope.spawn(|| {
                        OAuth2Manager::new()
                            .with_credential_user(Some(user))
                            .delete_tokens(OAuthProvider::Box, "shared-profile")
                    });
                    // The sign-out's delete waits on this write lock: the
                    // rotation filed for the record it read lands meanwhile.
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    file_pending_rotation(Some(user), account, kept(), "test");
                    drop(write_lock);
                    signing_out.join().unwrap().expect("the sign-out");
                });
                assert_eq!(
                    pending_rotation_record(Some(user), account),
                    None,
                    "account {user}: a rotation kept during the delete ends with the sign-out"
                );
            };

            // The non-owner: its row is the only copy.
            let row = stored_row(store, second, account).expect("the account's row");
            race(second, &|| PendingSource::Partition(second), &row);

            // The legacy owner: a partition copy, removed first under the lock.
            let vault = store.get(account).expect("the owner's token");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, account, "oauth", &vault,
            )
            .unwrap();
            drop(conn);
            race(first, &|| PendingSource::Vault, &vault);
        });
    }

    /// A refresh whose write finds the vault closed, locked between the
    /// refresh's read and the check its write makes in its own transaction,
    /// reports the closed vault, never a token whose owner changed.
    #[test]
    fn a_vault_closed_during_a_refresh_write_is_reported_as_closed() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_vault_closed_during_a_refresh_write_is_reported_as_closed",
        ) {
            return;
        }
        with_two_box_accounts(|_store, first, second, account| {
            let manager = OAuth2Manager::new().with_credential_user(Some(second));
            let observed = manager
                .load_token_record(OAuthProvider::Box, "shared-profile")
                .expect("read the account's token");
            assert!(
                matches!(observed.source, TokenSource::Partition(user) if user == second),
                "read from the account's row"
            );
            set_restore_wait(
                &crate::user_partitions::open_or_init_cli().unwrap(),
                first,
                second,
            );
            crate::user_partitions::BEFORE_REFRESH_ROW_CHECK.set(Some(Box::new(
                crate::credential_store::CredentialStore::clear_cache,
            )));
            let persisted = manager.persist_refreshed_record(
                account,
                &observed,
                &box_tokens("new-access", "new-refresh"),
            );
            assert!(
                matches!(&persisted, Err(ProviderError::Other(e)) if e == REFRESH_VAULT_CLOSED),
                "{persisted:?}"
            );
            // The rotation is kept, and written once the vault is open again.
            assert!(
                pending_rotation_record(Some(second), account)
                    .is_some_and(|record| record.contains("new-refresh")),
                "the rotation is kept"
            );
            crate::credential_store::CredentialStore::unlock_with_master(
                "signout-two-users-pass",
                None,
            )
            .expect("unlock again");
            end_restore_wait(
                &crate::user_partitions::open_or_init_cli().unwrap(),
                first,
                second,
            );
            let token = valid_token(
                &OAuth2Manager::new().with_credential_user(Some(second)),
                "shared-profile",
            );
            assert_eq!(token.ok().as_deref(), Some("new-access"));
            assert_eq!(pending_rotation_record(Some(second), account), None);
        });
    }

    /// The same for a token the vault holds alone, the vault locked between
    /// the refresh's read and its write: reported closed, not changed.
    #[test]
    fn a_vault_closed_before_a_vault_tokens_refresh_write_is_reported_as_closed() {
        use crate::credential_store::CredentialStore;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_vault_closed_before_a_vault_tokens_refresh_write_is_reported_as_closed",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("vault-closed-refresh-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("vault-closed-refresh-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "solo");
        let record = serde_json::json!({
            "access_token": "old-access", "refresh_token": "old-refresh",
            "expires_at": null, "token_type": "Bearer", "scopes": [],
            "owner_family": "v1:solo",
        })
        .to_string();
        store.store(&account, &record).expect("the vault's token");
        let manager = OAuth2Manager::new()
            .with_credential_user(Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT));
        let observed = manager
            .load_token_record(OAuthProvider::Box, "solo")
            .expect("read the vault's token");
        assert!(
            matches!(observed.source, TokenSource::Vault),
            "read from the vault"
        );
        CredentialStore::clear_cache();
        let persisted = manager.persist_refreshed_record(
            &account,
            &observed,
            &box_tokens("new-access", "new-refresh"),
        );
        assert!(
            matches!(&persisted, Err(ProviderError::Other(e)) if e == REFRESH_VAULT_CLOSED),
            "{persisted:?}"
        );
        // The rotation is kept, and written once the vault is open again.
        assert!(
            pending_rotation_record(None, &account)
                .is_some_and(|record| record.contains("new-refresh")),
            "the rotation is kept"
        );
        CredentialStore::unlock_with_master("vault-closed-refresh-pass", None).expect("unlock");
        let token = valid_token(&manager, "solo");
        let saved = CredentialStore::from_cache()
            .expect("cached vault")
            .get(&account)
            .expect("the vault's token");
        CredentialStore::clear_cache();
        assert_eq!(token.ok().as_deref(), Some("new-access"));
        assert!(saved.contains("new-refresh"), "the kept rotation is saved");
        assert_eq!(pending_rotation_record(None, &account), None);
    }

    /// A token miss with no legacy file and no claim answers "no stored
    /// authorization" and takes no lock: the lock file is never created.
    #[test]
    fn a_token_miss_with_nothing_on_disk_takes_no_legacy_lock() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        let result: Result<(), _> =
            with_stored_legacy_token_claim(&Mutex::new(None), &original, |_, _| {
                panic!("nothing to migrate")
            });
        assert!(
            matches!(&result, Err(ProviderError::AuthenticationFailed(message)) if message == "No stored authorization"),
            "{result:?}"
        );
        assert!(
            !original.with_extension("migration.lock").exists(),
            "no lock was taken"
        );
    }

    #[cfg(unix)]
    #[test]
    fn enolck_disables_migration_like_a_filesystem_without_locks() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        std::fs::write(&original, "authorization").unwrap();
        for failure in [enolck as fn() -> _, unsupported_lock] {
            let guard =
                LegacyTokenGuard::lock_with(
                    &original,
                    LegacyLockUse::Migration,
                    |_| Err(failure()),
                )
                .unwrap();
            assert!(guard.0.is_none());
            let result: Result<(), _> =
                with_legacy_claim_guard(&Mutex::new(None), &original, guard, |_, _| {
                    panic!("an unlocked guard must not migrate")
                });
            assert!(matches!(
                result,
                Err(ProviderError::AuthenticationFailed(_))
            ));
            assert_eq!(std::fs::read_to_string(&original).unwrap(), "authorization");
        }
    }

    #[test]
    fn signout_on_a_filesystem_without_locks_still_purges_claims() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        std::fs::write(
            original.with_extension(format!("migration-{}", uuid::Uuid::new_v4())),
            "A",
        )
        .unwrap();
        let guard = LegacyTokenGuard::lock_with(&original, LegacyLockUse::Signout, |_| {
            Err(unsupported_lock())
        })
        .unwrap();
        assert!(guard.0.is_none());
        let cache = Mutex::new(Some(HashMap::new()));
        with_legacy_signout_guard(&cache, &original, guard, |tokens| {
            *tokens = None;
            Ok(())
        })
        .unwrap();
        assert!(cache.lock().unwrap().is_none());
        assert!(ClaimedTokenFile::recovery_paths(&original)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn lock_errors_are_classified_by_what_they_prove() {
        assert_eq!(
            legacy_lock_failure(&std::io::Error::from(std::io::ErrorKind::Unsupported)),
            LegacyLockFailure::NoLocks
        );
        #[cfg(unix)]
        {
            for code in [libc::ENOSYS, libc::EOPNOTSUPP] {
                assert_eq!(
                    legacy_lock_failure(&std::io::Error::from_raw_os_error(code)),
                    LegacyLockFailure::NoLocks
                );
            }
            assert_eq!(
                legacy_lock_failure(&std::io::Error::from_raw_os_error(libc::ENOLCK)),
                LegacyLockFailure::Unproven
            );
        }
        assert_eq!(
            legacy_lock_failure(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            LegacyLockFailure::Other
        );
    }

    #[cfg(unix)]
    #[test]
    fn signout_overwrites_a_stranded_claim_before_unlinking_it() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        let claim = original.with_extension(format!("migration-{}", uuid::Uuid::new_v4()));
        std::fs::write(&claim, "refresh-token-secret").unwrap();
        // A second name keeps the claim's blocks readable after the unlink.
        let witness = dir.path().join("witness");
        std::fs::hard_link(&claim, &witness).unwrap();
        with_legacy_signout(&Mutex::new(None), &original, |_| Ok(())).unwrap();
        assert!(!claim.exists());
        let left = std::fs::read(&witness).unwrap();
        assert!(
            !String::from_utf8_lossy(&left).contains("refresh-token-secret"),
            "the plaintext must be overwritten, not only unlinked"
        );
    }

    #[tokio::test]
    async fn refresh_lease_file_name_is_safe_for_a_profile_id_with_a_separator() {
        let dir = tempfile::tempdir().unwrap();
        let slug = "oauth_box_rclone-team/drive..\\x-1";
        let lease = RefreshLease::acquire_in(dir.path(), slug)
            .await
            .unwrap()
            .expect("a free lease is granted");
        assert_eq!(lease.path.parent().unwrap(), dir.path());
        assert!(lease.path.is_file());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["refresh-oauth_box_rclone-team_drive___x-1.lock"]);
    }

    /// Run in its own process under a watchdog: `tokio::time::timeout` cannot
    /// interrupt a retry loop that never yields, so a regression to a spin
    /// would hang the suite instead of failing; the watchdog kills the child
    /// and the test fails.
    #[cfg(unix)]
    #[test]
    fn a_stale_lease_that_cannot_be_removed_is_an_error_not_a_spin() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child_within(
            "providers::oauth2::tests::a_stale_lease_that_cannot_be_removed_is_an_error_not_a_spin",
            Some(std::time::Duration::from_secs(60)),
        ) {
            return;
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(stale_lease_that_cannot_be_removed());
    }

    #[cfg(unix)]
    async fn stale_lease_that_cannot_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the lease path: create_new sees it, unlink cannot
        // remove it.
        let lock_path = dir.path().join("refresh-stuck.lock");
        std::fs::create_dir(&lock_path).unwrap();
        let stale = std::time::SystemTime::now()
            - std::time::Duration::from_secs(RefreshLease::STALE_SECS + 60);
        filetime::set_file_mtime(&lock_path, filetime::FileTime::from_system_time(stale)).unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            RefreshLease::acquire_in(dir.path(), "stuck"),
        )
        .await
        .expect("acquisition must return instead of retrying forever");
        let message = match result {
            Err(error) => error.to_string(),
            Ok(_) => panic!("an unremovable stale lease cannot be granted"),
        };
        assert!(message.contains("lease storage unavailable"));
    }

    #[test]
    fn crashed_legacy_claim_is_recovered_without_resurrecting_a_newer_login() {
        const MODE: &str = "AEROFTP_LEGACY_CRASH_CLAIM";
        const TEST: &str = "providers::oauth2::tests::crashed_legacy_claim_is_recovered_without_resurrecting_a_newer_login";
        if let Some(path) = std::env::var_os(MODE) {
            let path = std::path::PathBuf::from(path);
            let _guard = LegacyTokenGuard::acquire(&path).unwrap();
            let _claimed = ClaimedTokenFile::claim(&path).unwrap();
            std::process::exit(0); // No destructors, like a killed migrator.
        }
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        let crash = || {
            assert!(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--test-threads=1"])
                .env(MODE, &original)
                .status()
                .unwrap()
                .success());
            assert!(!original.exists());
        };
        std::fs::write(&original, "A").unwrap();
        crash();
        let recovered = with_legacy_token_claim(&Mutex::new(None), &original, |_, claimed| {
            let value = std::fs::read_to_string(&claimed.path).unwrap();
            claimed.discard()?;
            Ok(value)
        })
        .unwrap();
        assert_eq!(recovered, "A");
        std::fs::write(&original, "A").unwrap();
        crash();
        std::fs::write(&original, "B").unwrap();
        {
            let _guard = LegacyTokenGuard::acquire(&original).unwrap();
            assert_eq!(std::fs::read_to_string(&original).unwrap(), "B");
            std::fs::remove_file(&original).unwrap(); // Real sign-out lock scope.
        }
        let _guard = LegacyTokenGuard::acquire(&original).unwrap();
        assert!(!original.exists(), "old A must never return after sign-out");
    }

    #[test]
    fn claimed_plaintext_cleanup_never_deletes_a_new_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        std::fs::write(&original, "A").unwrap();
        let claimed = super::ClaimedTokenFile::claim(&original).unwrap();
        std::fs::write(&original, "B").unwrap();
        assert_eq!(std::fs::read_to_string(&claimed.path).unwrap(), "A");
        claimed.discard().unwrap();
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "B");
    }

    #[test]
    fn claimed_plaintext_restores_on_failure_without_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("legacy.json");
        std::fs::write(&original, "A").unwrap();
        drop(super::ClaimedTokenFile::claim(&original).unwrap());
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "A");
        let claimed = super::ClaimedTokenFile::claim(&original).unwrap();
        let recovery = claimed.path.clone();
        std::fs::write(&original, "B").unwrap();
        drop(claimed);
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "B");
        assert_eq!(std::fs::read_to_string(&recovery).unwrap(), "A");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&recovery).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    use super::*;

    /// A token request (exchange or refresh) to a server that accepts the
    /// connection and never answers. The clock is paused, so a limit elapses
    /// at once and the outer bound only fires when the request has none.
    #[tokio::test(start_paused = true)]
    async fn a_token_request_the_server_never_answers_ends() {
        use oauth2::AsyncHttpClient;
        let request = http::Request::builder()
            .method("POST")
            .uri(crate::providers::mute_http_endpoint())
            .body(b"grant_type=refresh_token".to_vec())
            .expect("request");
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            OAuth2HttpClient.call(request),
        )
        .await
        .expect("the token request is still waiting for the server after an hour");
        let error = outcome.expect_err("no answer").to_string();
        assert!(error.contains("did not answer within 30 s"), "{error}");
    }

    #[test]
    fn test_parse_callback_request() {
        let request = "GET /callback?code=abc123&state=xyz789 HTTP/1.1\r\nHost: localhost\r\n";
        let (code, state) = parse_callback_request(request).unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state, "xyz789");
    }

    #[test]
    fn test_oauth_config_google() {
        let config = OAuthConfig::google("client_id", "client_secret");
        assert_eq!(config.provider, OAuthProvider::Google);
        assert!(!config.scopes.is_empty());
    }

    #[test]
    #[ignore = "process-global vault/session/env; run alone with --ignored --test-threads=1"]
    fn legacy_singleton_fails_closed_for_locked_legacy_owner() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("oauth-owner-test-pass")
            .expect("bootstrap vault");
        CredentialStore::unlock_with_master("oauth-owner-test-pass", None).expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let owner = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("legacy owner");
        partitions::change_user_passphrase(
            &conn,
            &root_key,
            owner.id,
            None,
            Some("legacy-owner-pass"),
        )
        .expect("protect legacy owner");

        let manager = OAuth2Manager::new();
        let vault_json = serde_json::to_string(&StoredTokens {
            access_token: "locked-vault-decoy".into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        })
        .expect("vault decoy");
        store
            .store("oauth_dropbox", &vault_json)
            .expect("seed vault decoy");
        *MEMORY_TOKEN_CACHE.lock().expect("memory cache") = None;
        partitions::cli_lock_session();

        let error = manager
            .load_tokens(OAuthProvider::Dropbox, "")
            .expect_err("locked owner must not read the global vault");
        assert!(format!("{error:?}").contains("USER_LOCKED"), "{error:?}");
        assert!(!format!("{error:?}").contains("locked-vault-decoy"));

        store.delete("oauth_dropbox").expect("remove vault decoy");
        let memory_json = serde_json::to_string(&StoredTokens {
            access_token: "locked-memory-decoy".into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        })
        .expect("memory decoy");
        *MEMORY_TOKEN_CACHE.lock().expect("memory cache") =
            Some(HashMap::from([("oauth_dropbox".to_string(), memory_json)]));
        let error = manager
            .load_tokens(OAuthProvider::Dropbox, "")
            .expect_err("locked owner must not read the memory cache");
        assert!(format!("{error:?}").contains("USER_LOCKED"), "{error:?}");
        assert!(!format!("{error:?}").contains("locked-memory-decoy"));
        assert!(MEMORY_TOKEN_CACHE
            .lock()
            .expect("memory cache")
            .as_ref()
            .is_some_and(|map| map.contains_key("oauth_dropbox")));

        *MEMORY_TOKEN_CACHE.lock().expect("memory cache") = None;
        let legacy_path = OAuth2Manager::token_dir()
            .expect("token directory")
            .join("oauth2_dropbox.json");
        std::fs::write(&legacy_path, &vault_json).expect("seed plaintext decoy");
        let error = manager
            .load_tokens(OAuthProvider::Dropbox, "")
            .expect_err("locked owner must not read the plaintext fallback");
        assert!(format!("{error:?}").contains("USER_LOCKED"), "{error:?}");
        assert!(!format!("{error:?}").contains("locked-vault-decoy"));
        assert!(
            legacy_path.exists(),
            "locked read must not migrate or delete"
        );

        // The lock alone refuses even while the vault is closed, before the
        // memory or plaintext fallbacks run.
        CredentialStore::clear_cache();
        let error = manager
            .load_tokens(OAuthProvider::Dropbox, "")
            .expect_err("locked owner must not read plaintext with the vault closed");
        assert!(format!("{error:?}").contains("USER_LOCKED"), "{error:?}");
        assert!(legacy_path.exists(), "closed-vault read must not migrate");
        CredentialStore::unlock_with_master("oauth-owner-test-pass", None).expect("reopen vault");

        partitions::unlock_user(&conn, &root_key, owner.id, Some("legacy-owner-pass"))
            .expect("unlock legacy owner");
        store
            .store("oauth_dropbox", &vault_json)
            .expect("restore positive control");
        let unlocked = manager
            .load_tokens(OAuthProvider::Dropbox, "")
            .expect("unlocked legacy owner retains migration path");
        assert_eq!(unlocked.access_token, "locked-vault-decoy");

        let nonowner = partitions::create_user(&mut conn, &root_key, "Nonowner", None, None, None)
            .expect("create nonowner");
        partitions::set_active_user(&conn, nonowner.id).expect("activate nonowner");
        let error = manager
            .load_tokens(OAuthProvider::Dropbox, "")
            .expect_err("nonowner must not inherit the legacy singleton");
        assert!(!format!("{error:?}").contains("locked-vault-decoy"));

        // A non-owner singleton login lives in its own partition only: the
        // legacy owner's global token and plaintext file survive store/delete.
        let global_access = || {
            serde_json::from_str::<StoredTokens>(&store.get("oauth_dropbox").expect("owner token"))
                .expect("owner token json")
                .access_token
                .clone()
        };
        let nonowner_tokens = StoredTokens {
            access_token: "nonowner-token".into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        };
        manager
            .store_tokens(OAuthProvider::Dropbox, "", &nonowner_tokens)
            .expect("nonowner stores its own singleton");
        assert_eq!(global_access(), "locked-vault-decoy");
        assert_eq!(
            manager
                .load_tokens(OAuthProvider::Dropbox, "")
                .expect("nonowner reads its own singleton")
                .access_token,
            "nonowner-token"
        );
        manager
            .delete_tokens(OAuthProvider::Dropbox, "")
            .expect("nonowner logout");
        assert!(manager.load_tokens(OAuthProvider::Dropbox, "").is_err());
        assert_eq!(global_access(), "locked-vault-decoy");
        assert!(legacy_path.exists(), "nonowner logout keeps owner files");

        // Profile-bound tokens of a non-owner, written at runtime or by an import,
        // stay in its partition too, so the legacy owner cannot read them back
        // through its vault fallback when both carry the same profile id.
        manager
            .store_tokens(OAuthProvider::Dropbox, "shared-profile", &nonowner_tokens)
            .expect("nonowner stores a profile-bound token");
        let imported = serde_json::to_string(&nonowner_tokens).expect("import json");
        partitions::store_credential_for_user_typed_dual(
            &store,
            nonowner.id,
            "oauth_dropbox_imported-profile",
            "oauth",
            &imported,
        )
        .expect("import writes the nonowner token");
        partitions::store_active_credential_typed_dual(
            &store,
            "jottacloud_refresh_imported-profile",
            "jottacloud_refresh",
            &imported,
        )
        .expect("import writes the nonowner Jottacloud chain");
        for key in [
            "oauth_dropbox_shared-profile",
            "oauth_dropbox_imported-profile",
            "jottacloud_refresh_imported-profile",
        ] {
            assert!(
                store.get(key).is_err(),
                "{key} must not reach the shared vault"
            );
        }
        assert_eq!(
            manager
                .load_tokens(OAuthProvider::Dropbox, "imported-profile")
                .expect("nonowner reads its imported token")
                .access_token,
            "nonowner-token"
        );

        partitions::set_active_user(&conn, owner.id).expect("reactivate owner");
        partitions::unlock_user(&conn, &root_key, owner.id, Some("legacy-owner-pass"))
            .expect("unlock owner after switch");
        assert_eq!(
            manager
                .load_tokens(OAuthProvider::Dropbox, "")
                .expect("owner keeps its singleton")
                .access_token,
            "locked-vault-decoy"
        );
        // The owner may still lazily rebind its own legacy singleton; it must
        // never receive the other user's token for the shared profile id.
        let owner_view = manager.load_tokens(OAuthProvider::Dropbox, "shared-profile");
        assert!(
            !format!("{owner_view:?}").contains("nonowner-token"),
            "{owner_view:?}"
        );

        *MEMORY_TOKEN_CACHE.lock().expect("memory cache") = None;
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

    /// Issue #214: an empty `profile_id` keeps the legacy singleton vault key,
    /// preserving historic behaviour for callers that have not yet been wired
    /// through the per-profile flow.
    #[test]
    fn test_token_account_key_legacy_when_profile_id_empty() {
        let key = OAuth2Manager::token_account_key(OAuthProvider::Google, "");
        assert_eq!(key, "oauth_google");
        assert_eq!(
            key,
            OAuth2Manager::legacy_token_account_key(OAuthProvider::Google)
        );
    }

    /// Issue #214: a non-empty `profile_id` switches to the per-profile vault
    /// key so two saved profiles for the same provider (work + personal
    /// Google Drive) can coexist on the same device.
    #[test]
    fn test_token_account_key_per_profile_when_profile_id_present() {
        let work = OAuth2Manager::token_account_key(OAuthProvider::Google, "abc-123");
        let personal = OAuth2Manager::token_account_key(OAuthProvider::Google, "def-456");
        assert_eq!(work, "oauth_google_abc-123");
        assert_eq!(personal, "oauth_google_def-456");
        assert_ne!(work, personal);
    }

    /// Issue #214: `with_profile_id` is the public surface for binding a
    /// configuration to a profile id; the value flows through to the vault
    /// key composer.
    #[test]
    fn test_with_profile_id_threaded_into_account_key() {
        let config = OAuthConfig::google("cid", "csec").with_profile_id("server-7f3a");
        assert_eq!(config.profile_id(), "server-7f3a");
        let key = OAuth2Manager::token_account_key(config.provider, config.profile_id());
        assert_eq!(key, "oauth_google_server-7f3a");
    }

    #[tokio::test]
    async fn refresh_lease_raii_and_stale_steal() {
        // F5 #1: the cross-process lease must be exclusive while held,
        // self-clean on drop, and steal a stale (crashed-holder) lock.
        let slug = format!("test_lease_{}", std::process::id());
        let dir = OAuth2Manager::token_dir().expect("token dir");
        let lock_path = dir.join(format!("refresh-{}.lock", slug));
        let _ = std::fs::remove_file(&lock_path);

        // Fresh acquire wins and creates the lock file.
        let lease = RefreshLease::acquire_checked(&slug)
            .await
            .unwrap()
            .expect("first acquire");
        assert!(lock_path.exists(), "lock file must exist while held");

        // Drop releases and removes the file.
        drop(lease);
        assert!(
            !lock_path.exists(),
            "lock file must be removed on lease drop"
        );

        // A stale lock (older than STALE_SECS) gets stolen, not deadlocked.
        std::fs::write(&lock_path, b"99999 0").unwrap();
        let stale = std::time::SystemTime::now()
            - std::time::Duration::from_secs(RefreshLease::STALE_SECS + 5);
        filetime::set_file_mtime(&lock_path, filetime::FileTime::from_system_time(stale)).unwrap();
        let stolen = RefreshLease::acquire_checked(&slug)
            .await
            .unwrap()
            .expect("stale lock must be stolen");
        assert!(lock_path.exists());
        drop(stolen);
        assert!(!lock_path.exists());
    }

    // ---- DAG-P1-05B: shared refresh ownership across transfer clones ----

    #[test]
    fn oauth_manager_clone_shares_refresh_guard_and_pending_verifiers() {
        let primary = OAuth2Manager::new();
        let worker = primary.clone();
        assert!(
            Arc::ptr_eq(&primary.refresh_guard, &worker.refresh_guard),
            "clone must share the in-process refresh mutex"
        );
        assert!(
            Arc::ptr_eq(&primary.pending_verifiers, &worker.pending_verifiers),
            "clone must share pending PKCE verifiers"
        );
        // Distinct manager instances stay independent.
        let other = OAuth2Manager::new();
        assert!(!Arc::ptr_eq(&primary.refresh_guard, &other.refresh_guard));
    }

    #[tokio::test]
    async fn concurrent_clones_enter_at_most_one_refresh_critical_section() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;
        use std::time::Duration;

        let primary = OAuth2Manager::new();
        let clones: Vec<OAuth2Manager> = (0..8).map(|_| primary.clone()).collect();
        let in_flight = StdArc::new(AtomicUsize::new(0));
        let peak = StdArc::new(AtomicUsize::new(0));
        let mut set = tokio::task::JoinSet::new();
        for m in clones {
            let in_flight = StdArc::clone(&in_flight);
            let peak = StdArc::clone(&peak);
            set.spawn(async move {
                let _guard = m.refresh_guard.lock().await;
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // Hold long enough that concurrent tasks would overlap if the
                // mutex were not shared / exclusive.
                tokio::time::sleep(Duration::from_millis(40)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
            });
        }
        while set.join_next().await.is_some() {}
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "shared refresh_guard must admit only one critical section at a time"
        );
    }

    /// Runs in a re-executed copy of the test binary with its own config, vault
    /// and partition DB, as `native_relocation_tests` does, so the developer's
    /// real vault and active user are never read or written.
    #[test]
    fn clones_re_read_shared_profile_token_source() {
        const MODE: &str = "AEROFTP_OAUTH_CLONES_TEST";
        const TEST: &str = "providers::oauth2::tests::clones_re_read_shared_profile_token_source";
        if std::env::var(MODE).as_deref() == Ok("child") {
            crate::credential_store::CredentialStore::init().expect("temporary vault");
            let store =
                crate::credential_store::CredentialStore::from_cache().expect("cached vault");
            crate::user_partitions::init_or_migrate_cli(&store).expect("partitions");
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(clones_re_read_shared_profile_token_source_body());
            return;
        }
        let executable = std::env::current_exe().expect("test binary");
        let root = tempfile::Builder::new()
            .prefix("oauth-clones-")
            .tempdir_in(executable.parent().expect("binary directory"))
            .expect("temporary root");
        let child = root
            .path()
            .join(format!("oauth-clones-test{}", std::env::consts::EXE_SUFFIX));
        std::fs::hard_link(&executable, &child)
            .or_else(|_| std::fs::copy(&executable, &child).map(|_| ()))
            .expect("child binary");
        std::fs::write(root.path().join("portable.marker"), b"").expect("portable marker");
        let empty_path = root.path().join("no-external-tools");
        std::fs::create_dir(&empty_path).expect("empty PATH");
        let output = std::process::Command::new(child)
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(MODE, "child")
            .env("PATH", empty_path)
            .env(
                "AEROFTP_MASTER_PASSWORD",
                "synthetic oauth clones fixture master",
            )
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-oauth-clones",
            )
            .output()
            .expect("run isolated child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn clones_re_read_shared_profile_token_source_body() {
        use secrecy::ExposeSecret;

        {
            let manager = OAuth2Manager::new();
            let provider = OAuthProvider::GooglePhotos;
            let dir = OAuth2Manager::token_dir().unwrap();
            let path = dir.join("oauth2_googlephotos.json");
            let old = serde_json::to_string(&StoredTokens {
                access_token: "old-legacy".into(),
                refresh_token: None,
                expires_at: None,
                token_type: "Bearer".into(),
                scopes: vec![],
            })
            .unwrap();
            let fresh = old.replace("old-legacy", "fresh-login");
            std::fs::write(&path, &old).unwrap();
            let claimed = ClaimedTokenFile::claim(&path).unwrap();
            let store = crate::credential_store::CredentialStore::from_cache().unwrap();
            let account = OAuth2Manager::token_account_key(provider, "migration-winner");
            // Login B wins after legacy A was claimed but before insertion.
            store.store(&account, &fresh).unwrap();
            let winner =
                OAuth2Manager::migrate_claimed_to_vault(&store, &account, &old, None, claimed)
                    .unwrap();
            assert_eq!(winner.tokens.access_token, "fresh-login");
            assert!(!path.exists());
            assert!(manager
                .load_token_record(provider, "second-profile")
                .is_err());
            assert_eq!(
                manager
                    .load_tokens(provider, "migration-winner")
                    .unwrap()
                    .access_token,
                "fresh-login"
            );
            store.delete(&account).unwrap();
        }

        let primary = OAuth2Manager::new();
        let profile = format!("p1-05b-oauth-{}", std::process::id());
        // Clean any leftover from a previous run of this process.
        let _ = primary.delete_tokens(OAuthProvider::Dropbox, &profile);

        let tokens = StoredTokens {
            access_token: "winner-access-token".to_string(),
            refresh_token: Some("winner-refresh-token".to_string()),
            // Far future so get_valid_token does not attempt a network refresh.
            expires_at: Some(chrono::Utc::now().timestamp() + 3600),
            token_type: "Bearer".to_string(),
            scopes: vec![],
        };
        primary
            .store_tokens(OAuthProvider::Dropbox, &profile, &tokens)
            .expect("store");

        let config = OAuthConfig::dropbox("app-key", "app-secret").with_profile_id(&profile);
        let workers: Vec<OAuth2Manager> = (0..4).map(|_| primary.clone()).collect();
        let mut set = tokio::task::JoinSet::new();
        for w in workers {
            let cfg = config.clone();
            set.spawn(async move {
                w.get_valid_token(&cfg)
                    .await
                    .map(|s| s.expose_secret().to_string())
                    .map_err(|e| e.to_string())
            });
        }
        let mut got = Vec::new();
        while let Some(res) = set.join_next().await {
            got.push(res.expect("join").expect("token"));
        }
        assert_eq!(got.len(), 4);
        assert!(
            got.iter().all(|t| t == "winner-access-token"),
            "all clones must re-read the same profile-scoped winning token"
        );

        // Distinct profile IDs stay independent (serialization keys differ).
        let other_profile = format!("{profile}-other");
        let other_tokens = StoredTokens {
            access_token: "other-access".to_string(),
            refresh_token: None,
            expires_at: Some(chrono::Utc::now().timestamp() + 3600),
            token_type: "Bearer".to_string(),
            scopes: vec![],
        };
        primary
            .store_tokens(OAuthProvider::Dropbox, &other_profile, &other_tokens)
            .expect("store other");
        let other_cfg =
            OAuthConfig::dropbox("app-key", "app-secret").with_profile_id(&other_profile);
        let other = primary
            .get_valid_token(&other_cfg)
            .await
            .expect("other token");
        assert_eq!(other.expose_secret(), "other-access");
        let original = primary.get_valid_token(&config).await.expect("original");
        assert_eq!(original.expose_secret(), "winner-access-token");

        // The backend tag survives a new manager/process with the same real
        // authorization, without retaining any JavaScript credentials/map.
        let owner = crate::sync_owner::GuiOwnerContext::capture().unwrap();
        let proof = primary.sync_owner_identity(&config).unwrap();
        let original_binding = owner.persistent_tag(&proof).unwrap().unwrap();
        let after_restart = OAuth2Manager::new();
        after_restart.get_valid_token(&config).await.unwrap();
        let restarted_proof = after_restart.sync_owner_identity(&config).unwrap();
        assert!(crate::sync_owner::bindings_match(
            &original_binding,
            &owner.persistent_tag(&restarted_proof).unwrap().unwrap()
        ));

        // A legitimate rotation preserves the encrypted provenance and remains
        // visible to all clones, without resealing them to another login.
        let account = OAuth2Manager::token_account_key(config.provider, &profile);
        let observed = primary
            .load_token_record(config.provider, &profile)
            .unwrap();
        let mut rotated = tokens.clone();
        rotated.access_token = "rotated-A".into();
        rotated.refresh_token = Some("rotated-refresh-A".into());
        primary
            .persist_refreshed_record(&account, &observed, &rotated)
            .unwrap();
        let cloned = primary.clone();
        assert_eq!(
            cloned
                .get_valid_token(&config)
                .await
                .unwrap()
                .expose_secret(),
            "rotated-A"
        );

        // A new login during an in-flight refresh wins storage; neither the
        // primary nor a clone is allowed to use that login as connection A.
        let before_login = primary
            .load_token_record(config.provider, &profile)
            .unwrap();
        primary
            .store_tokens(config.provider, &profile, &other_tokens)
            .unwrap();
        assert!(primary
            .persist_refreshed_record(&account, &before_login, &rotated)
            .is_err());
        assert_eq!(
            primary
                .load_tokens(config.provider, &profile)
                .unwrap()
                .access_token,
            "other-access"
        );
        assert!(primary
            .get_valid_token(&config)
            .await
            .unwrap_err()
            .to_string()
            .contains("CONNECTION_CHANGED"));
        assert!(cloned
            .get_valid_token(&config)
            .await
            .unwrap_err()
            .to_string()
            .contains("CONNECTION_CHANGED"));
        // Only a new connection may adopt the newly authorized account.
        let reconnected = OAuth2Manager::new();
        assert_eq!(
            reconnected
                .get_valid_token(&config)
                .await
                .unwrap()
                .expose_secret(),
            "other-access"
        );

        let changed_proof = reconnected.sync_owner_identity(&config).unwrap();
        let changed_binding = owner.persistent_tag(&changed_proof).unwrap().unwrap();
        assert!(!crate::sync_owner::bindings_match(
            &original_binding,
            &changed_binding
        ));
        let _ = primary.delete_tokens(OAuthProvider::Dropbox, &profile);
        let _ = primary.delete_tokens(OAuthProvider::Dropbox, &other_profile);
    }

    /// G1: the in-memory token cache honors the same block record: with the
    /// vault closed, a token the block hides does not come back through
    /// `load_tokens` either. Red if the memory fallback skips the block
    /// check.
    #[test]
    fn a_blocked_token_does_not_return_through_the_memory_cache() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_blocked_token_does_not_return_through_the_memory_cache",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("blocked-memory-pass").expect("bootstrap vault");
        CredentialStore::unlock_with_master("blocked-memory-pass", None).expect("unlock vault");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");

        let manager = OAuth2Manager::new();
        let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "mem-profile");
        let record = |access: &str| {
            serde_json::to_string(&TokenRecord {
                tokens: StoredTokens {
                    access_token: access.into(),
                    refresh_token: None,
                    expires_at: None,
                    token_type: "Bearer".into(),
                    scopes: vec![],
                },
                owner_family: Some("v1:blocked-memory".into()),
                client_id: None,
                region: None,
                source: TokenSource::Unavailable,
                credential_owner: None,
                raw: Zeroizing::new(String::new()),
            })
            .expect("serialize record")
        };
        // The vault holds the foreign value the block record hides, and the
        // same token sits in the process memory cache.
        store.store(&account, &record("vault-token")).unwrap();
        {
            let conn = partitions::open_or_init_cli().expect("partition DB");
            partitions::block_vault_secret(&conn, &account, "plan-token").expect("block record");
        }
        insert_memory_record(
            MEMORY_TOKEN_CACHE
                .lock()
                .expect("memory cache")
                .get_or_insert_with(HashMap::new),
            &account,
            record("memory-token"),
        );
        CredentialStore::clear_cache();

        let result = manager.load_tokens(OAuthProvider::Box, "mem-profile");
        let error = result.expect_err("the blocked token must not load");
        assert!(!format!("{error:?}").contains("memory-token"), "{error:?}");

        CredentialStore::clear_cache();
        *MEMORY_TOKEN_CACHE.lock().expect("memory cache") = None;
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(value) => std::env::set_var("AEROFTP_USER_PASSPHRASE", value),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    /// CodeRabbit r6034347929: the singleton's partition row and vault
    /// entry hold the same record. The first empty profile adopts it and
    /// the equal vault copy is consumed, so a second empty profile finds
    /// nothing to adopt. Red if the equal copy stays for the second load.
    #[test]
    fn an_equal_vault_copy_is_consumed_by_the_first_adoption() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::an_equal_vault_copy_is_consumed_by_the_first_adoption",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let account = OAuth2Manager::token_account_key(OAuthProvider::Box, "p");
            let record = |access: &str, refresh: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": "v1:singleton-owner",
                })
                .to_string()
            };
            let chain = record("s-access", "s-refresh");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, &legacy, "oauth", &chain,
            )
            .unwrap();
            store.store(&legacy, &chain).unwrap();

            let got = OAuth2Manager::new()
                .load_token_record(OAuthProvider::Box, "p")
                .expect("the singleton's chain is read");
            assert_eq!(got.tokens.access_token, "s-access");
            assert_eq!(
                stored_row(store, first, &account).as_deref(),
                Some(chain.as_str())
            );
            assert!(
                store.get(&legacy).is_err(),
                "the equal vault copy was consumed by the adoption"
            );
            let second_profile = OAuth2Manager::token_account_key(OAuthProvider::Box, "q");
            if let Ok(got) = OAuth2Manager::new().load_token_record(OAuthProvider::Box, "q") {
                assert_ne!(
                    got.tokens.access_token, "s-access",
                    "the second empty profile adopted the consumed copy"
                );
            }
            assert_eq!(stored_row(store, first, &second_profile), None);
        });
    }

    /// G2 (2457): a fresh singleton sign-in with a new owner family sits in
    /// the vault when an empty profile adopts the partition row's chain.
    /// The cleanup keeps it: only a record of the same authorization, or
    /// one whose owner_family is absent, is the spent predecessor.
    /// Red if every value different from the chain is deleted.
    #[test]
    fn a_fresh_singleton_sign_in_survives_the_adoption_cleanup() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::oauth2::tests::a_fresh_singleton_sign_in_survives_the_adoption_cleanup",
        ) {
            return;
        }
        with_two_box_accounts(|store, first, _second, _shared| {
            let legacy = OAuth2Manager::legacy_token_account_key(OAuthProvider::Box);
            let record = |access: &str, refresh: &str, family: &str| {
                serde_json::json!({
                    "access_token": access, "refresh_token": refresh,
                    "expires_at": null, "token_type": "Bearer", "scopes": [],
                    "owner_family": family,
                })
                .to_string()
            };
            let chain = record("s-access", "s-refresh", "v1:singleton-owner");
            // The fresh sign-in another manager just stored: a new
            // authorization, so a new family.
            let fresh = record("n-access", "n-refresh", "v1:fresh-sign-in");
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn, &root, first, &legacy, "oauth", &chain,
            )
            .unwrap();
            store.store(&legacy, &fresh).unwrap();

            let got = OAuth2Manager::new()
                .load_token_record(OAuthProvider::Box, "p")
                .expect("the singleton row's chain is read");
            assert_eq!(got.tokens.access_token, "s-access");
            assert_eq!(
                store.get(&legacy).ok().as_deref(),
                Some(fresh.as_str()),
                "the fresh sign-in's authorization is not the spent predecessor"
            );
        });
    }
}
