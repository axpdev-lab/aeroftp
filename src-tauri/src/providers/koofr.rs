//! Koofr Cloud Storage Provider: Native REST API v2.1
//!
//! European privacy-focused cloud storage with 10 GB free tier.
//! Mount-centric, path-based API: every file operation uses (mountId, path).
//!
//! Auth: App Password (HTTP Basic) or OAuth2 Bearer token.
//! API: <https://app.koofr.net/api/v2.1>
//! Content: <https://app.koofr.net/content/api/v2.1>

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, RANGE};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

use super::{
    response_bytes_with_limit, send_with_retry, FileVersion, HttpRetryConfig, ProviderConfig,
    ProviderError, ProviderType, RemoteEntry, ShareLinkCapabilities, ShareLinkInfo,
    ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider, TransferOptimizationHints,
    MAX_DOWNLOAD_TO_BYTES,
};

const API_BASE: &str = "https://app.koofr.net/api/v2.1";
const CONTENT_BASE: &str = "https://app.koofr.net/content/api/v2.1";
/// Version header recommended by Koofr for forward compatibility (lowercase for HeaderName::from_static)
const KOOFR_VERSION_HEADER: &str = "x-koofr-version";

#[cfg(debug_assertions)]
fn koofr_log(msg: &str) {
    eprintln!("[koofr] {}", msg);
}

#[cfg(not(debug_assertions))]
fn koofr_log(_msg: &str) {}

fn mask_credential(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    if let Some(at) = value.find('@') {
        let local = &value[..at];
        let domain = &value[at..];
        let visible = local.floor_char_boundary(3);
        format!("{}***{}", &local[..visible], domain)
    } else if value.len() <= 3 {
        "***".to_string()
    } else {
        format!("{}***", &value[..value.floor_char_boundary(3)])
    }
}

// ─── Configuration ───

pub struct KoofrConfig {
    /// Email address for authentication
    pub email: String,
    /// App password (generated at Koofr preferences)
    pub password: SecretString,
    /// Optional initial path to navigate to after connect
    pub initial_path: Option<String>,
}

impl KoofrConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let email = config
            .username
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("Email is required".into()))?;
        if email.is_empty() {
            return Err(ProviderError::InvalidConfig("Email cannot be empty".into()));
        }
        let password = config
            .password
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("App password is required".into()))?;
        if password.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "App password cannot be empty".into(),
            ));
        }
        Ok(Self {
            email,
            password: password.into(),
            initial_path: config.initial_path.clone(),
        })
    }
}

// ─── API Response Structures ───

#[derive(Debug, Deserialize)]
struct KoofrUser {
    #[serde(default)]
    id: String,
    #[serde(rename = "firstName", default)]
    first_name: Option<String>,
    #[serde(rename = "lastName", default)]
    last_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct KoofrMount {
    id: String,
    name: String,
    #[serde(rename = "type", default)]
    mount_type: Option<String>,
    #[serde(rename = "isPrimary", default)]
    is_primary: Option<bool>,
    #[serde(rename = "isShared", default)]
    is_shared: Option<bool>,
    #[serde(rename = "spaceTotal", default)]
    space_total: Option<i64>,
    #[serde(rename = "spaceUsed", default)]
    space_used: Option<i64>,
    #[serde(default)]
    online: bool,
    #[serde(rename = "canUpload", default)]
    can_upload: Option<bool>,
    #[serde(rename = "canWrite", default)]
    can_write: Option<bool>,
    #[serde(rename = "overQuota", default)]
    over_quota: Option<bool>,
    #[serde(rename = "origin", default)]
    origin: Option<String>,
}

/// Wrapper in case the API returns `{ "mounts": [...] }` instead of a bare array
#[derive(Debug, Deserialize)]
struct KoofrMountsResponse {
    mounts: Vec<KoofrMount>,
}

#[derive(Debug, Deserialize)]
struct KoofrFile {
    name: String,
    #[serde(rename = "type")]
    file_type: String,
    #[serde(default)]
    modified: i64,
    #[serde(default)]
    size: i64,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
    hash: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    tags: Option<HashMap<String, Vec<String>>>,
}

#[derive(Debug, Deserialize)]
struct KoofrFileList {
    files: Vec<KoofrFile>,
}

#[derive(Debug, Deserialize)]
struct KoofrFileInfo {
    #[serde(flatten)]
    file: KoofrFile,
}

// Koofr returns Unix milliseconds. Keep RFC 3339 strings from older
// responses and ignore unusable metadata on an otherwise valid link.
fn link_date<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let millis = match &value {
        serde_json::Value::String(text) => {
            if chrono::DateTime::parse_from_rfc3339(text).is_ok() {
                return Ok(Some(text.clone()));
            }
            text.parse::<i64>().ok()
        }
        _ => value.as_i64(),
    };
    Ok(millis
        .filter(|ms| *ms > 0)
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KoofrLink {
    id: String,
    url: Option<String>,
    short_url: Option<String>,
    has_password: Option<bool>,
    // validFrom is a validity boundary, not the creation time.
    #[serde(default, deserialize_with = "link_date")]
    created: Option<String>,
    #[serde(default, deserialize_with = "link_date")]
    valid_to: Option<String>,
    path: Option<String>,
}

impl KoofrLink {
    fn public_url(&self) -> Result<String, ProviderError> {
        self.short_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .or(self.url.as_deref())
            .filter(|url| !url.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| ProviderError::ParseError("Koofr link has no public URL".into()))
    }
}

#[derive(Debug, Deserialize)]
struct KoofrLinksResponse {
    links: Vec<KoofrLink>,
}

#[derive(Debug, Deserialize)]
struct KoofrVersionsResponse {
    versions: Vec<KoofrVersion>,
}

/// Koofr lists only past versions, oldest first (live 2026-11-16: three
/// uploads, two versions); the versions dialog reads row 0 as the current
/// one, so the file comes first, then the versions newest first.
/// The id of the current row a listing shows: the file it read (size, time
/// and hash) bound to `current`, so a download of that row reads those bytes
/// or nothing. Koofr names a file by its path only, so its id cannot bind it.
fn koofr_current_id(file: &KoofrFile) -> String {
    format!("{}:{}", koofr_file_state(file), super::CURRENT_VERSION_ID)
}

/// What a current row is bound to: size, modification time and hash.
fn koofr_file_state(file: &KoofrFile) -> String {
    format!(
        "{}.{}.{}",
        file.size,
        file.modified,
        file.hash.as_deref().unwrap_or("")
    )
}

/// Whether a [`koofr_file_state`] holds a hash: its third part.
fn koofr_state_has_hash(state: &str) -> bool {
    state
        .splitn(3, '.')
        .nth(2)
        .is_some_and(|hash| !hash.is_empty())
}

/// The file state a bound current id names, `None` for any other id.
fn koofr_bound_current(version_id: &str) -> Option<&str> {
    version_id
        .strip_suffix(super::CURRENT_VERSION_ID)?
        .strip_suffix(':')
}

fn versions_in_dialog_order(
    mut versions: Vec<KoofrVersion>,
    file: &RemoteEntry,
) -> Vec<FileVersion> {
    versions.sort_by_key(|v| std::cmp::Reverse(v.modified));
    std::iter::once(super::current_version_of(file))
        .chain(versions.iter().map(|v| FileVersion {
            id: v.id.clone(),
            modified: KoofrProvider::format_timestamp(v.modified),
            size: v.size.max(0) as u64,
            modified_by: None,
            deleted: false,
        }))
        .collect()
}

#[derive(Debug, Deserialize)]
struct KoofrVersion {
    id: String,
    #[serde(rename = "type")]
    #[allow(dead_code)]
    version_type: Option<String>,
    #[serde(default)]
    modified: i64,
    #[serde(default)]
    size: i64,
    #[serde(rename = "contentType")]
    #[allow(dead_code)]
    content_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KoofrTrashResponse {
    files: Vec<KoofrTrashFile>,
    #[serde(rename = "pageInfo")]
    #[allow(dead_code)]
    page_info: Option<KoofrPageInfo>,
}

#[derive(Debug, Deserialize)]
pub struct KoofrTrashFile {
    name: String,
    path: String,
    #[serde(rename = "mountId")]
    #[allow(dead_code)]
    mount_id: Option<String>,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    deleted: i64,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KoofrPageInfo {
    #[allow(dead_code)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KoofrSearchResponse {
    hits: Vec<KoofrSearchHit>,
}

#[derive(Debug, Deserialize)]
struct KoofrSearchHit {
    name: String,
    path: String,
    #[serde(rename = "type")]
    hit_type: String,
    #[serde(default)]
    modified: i64,
    #[serde(default)]
    size: i64,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
    #[serde(rename = "mountId")]
    #[allow(dead_code)]
    mount_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KoofrError {
    error: Option<KoofrErrorInner>,
}

#[derive(Debug, Deserialize)]
struct KoofrErrorInner {
    code: Option<String>,
    message: Option<String>,
}

// ─── Provider ───

pub struct KoofrProvider {
    config: KoofrConfig,
    client: reqwest::Client,
    connected: bool,
    mount_id: String,
    current_path: String,
    space_total: i64,
    space_used: i64,
    account_email: Option<String>,
    account_id: Option<String>,
    /// Multi-thread concurrent-Range download (rclone `--multi-thread-streams`).
    /// `1` = disabled (default). Set via `set_multi_thread_download`.
    multi_thread_streams: usize,
    /// What the last `download` read, see `DownloadTime`.
    download_time: super::multi_thread::DownloadTime,
    /// The caller saw a refusal: the next `download` reads a moved object.
    expects_moved_source: bool,
    /// Files at or above this size use the concurrent-Range path when
    /// `multi_thread_streams >= 2`.
    multi_thread_cutoff: u64,
    /// Test-only content API base (`http://127.0.0.1:port`) for local HTTP
    /// fixtures. Production paths never set it.
    #[cfg(test)]
    content_base_override: Option<String>,
    /// Test-only API base (`http://127.0.0.1:port`) for local HTTP fixtures.
    /// Production paths never set it.
    #[cfg(test)]
    api_base_override: Option<String>,
}

/// Provider-specific hard cap on concurrent Range streams (mirrors S3's 16).
const KOOFR_MULTI_THREAD_MAX_STREAMS: usize = 16;

/// Koofr server text in an error, by its length only: a message, code or
/// body can echo anything the request carried, an app password included,
/// and no pattern scrub can tell an arbitrary password from other text.
fn koofr_text_not_shown(what: &str, text: &str) -> String {
    if text.is_empty() {
        format!("no {what}")
    } else {
        format!("a {what} of {} bytes, not shown", text.len())
    }
}

impl KoofrProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: KoofrConfig) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .connect_timeout(crate::providers::http_limits::limit(Duration::from_secs(
                30,
            )))
            // 1800s (30 min): see webdav.rs rationale. The Koofr 1 GiB
            // benchmark on a residential connection consistently exceeded
            // 5 minutes wall-clock per run.
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            config,
            client,
            connected: false,
            mount_id: String::new(),
            current_path: "/".into(),
            space_total: 0,
            space_used: 0,
            account_email: None,
            account_id: None,
            download_time: Default::default(),
            expects_moved_source: false,
            multi_thread_streams: 1,
            multi_thread_cutoff: 8 * 1024 * 1024,
            #[cfg(test)]
            content_base_override: None,
            #[cfg(test)]
            api_base_override: None,
        }
    }

    /// Base of the REST API.
    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.api_base_override {
            return base.as_str();
        }
        API_BASE
    }

    /// Base of the content API (uploads and downloads).
    fn content_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.content_base_override {
            return base.as_str();
        }
        CONTENT_BASE
    }

    /// Build Basic Auth header: base64(email:password)
    fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let credentials = format!(
            "{}:{}",
            self.config.email,
            self.config.password.expose_secret()
        );
        let encoded = STANDARD.encode(credentials.as_bytes());
        HeaderValue::from_str(&format!("Basic {}", encoded)).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Invalid characters in credentials: {}", e))
        })
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}{}", self.api_base(), path)
    }

    fn version_header() -> (HeaderName, HeaderValue) {
        (
            HeaderName::from_static(KOOFR_VERSION_HEADER),
            HeaderValue::from_static("2.1"),
        )
    }

    /// GET with retry and auth
    async fn get(&self, url: &str) -> Result<reqwest::Response, ProviderError> {
        let (vk, vv) = Self::version_header();
        let request = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(vk, vv)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    /// POST JSON with retry and auth
    async fn post_json(
        &self,
        url: &str,
        body: &impl Serialize,
    ) -> Result<reqwest::Response, ProviderError> {
        let json = serde_json::to_vec(body)
            .map_err(|e| ProviderError::InvalidConfig(format!("JSON serialize failed: {}", e)))?;
        let (vk, vv) = Self::version_header();
        let request = self
            .client
            .post(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .header(vk, vv)
            .body(json)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    /// PUT JSON with retry and auth
    async fn put_json(
        &self,
        url: &str,
        body: &impl Serialize,
    ) -> Result<reqwest::Response, ProviderError> {
        let json = serde_json::to_vec(body)
            .map_err(|e| ProviderError::InvalidConfig(format!("JSON serialize failed: {}", e)))?;
        let (vk, vv) = Self::version_header();
        let request = self
            .client
            .put(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .header(vk, vv)
            .body(json)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    /// DELETE with retry and auth
    async fn delete_req(&self, url: &str) -> Result<reqwest::Response, ProviderError> {
        let (vk, vv) = Self::version_header();
        let request = self
            .client
            .delete(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(vk, vv)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    /// Parse error from response body
    async fn parse_error(resp: reqwest::Response) -> ProviderError {
        let status = resp.status().as_u16();
        // Read under the listing cap: a refusal is never buffered whole.
        let body = super::version_listing_text(resp).await.unwrap_or_default();
        Self::classify_koofr_error(status, &body)
    }

    /// Pure status+body -> ProviderError classifier (extracted from `parse_error`
    /// so it can be unit-tested without a live `reqwest::Response`). The Koofr API
    /// returns a JSON `{ "error": { "code", "message" } }`; the body-level code
    /// drives the mapping, but absence also needs HTTP 404: a body cannot
    /// erase a permission, rate-limit or server failure.
    fn classify_koofr_error(status: u16, body: &str) -> ProviderError {
        // Preserve the original message shape: `reqwest::StatusCode` Displays as
        // "<code> <reason>" (e.g. "404 Not Found"), so reconstruct it from the u16.
        let status_text = reqwest::StatusCode::from_u16(status)
            .map(|s| s.to_string())
            .unwrap_or_else(|_| status.to_string());

        if let Ok(err) = serde_json::from_str::<KoofrError>(body) {
            if let Some(inner) = err.error {
                let code = inner.code.as_deref().unwrap_or("");
                // Koofr's own words are never shown: the error says what
                // happened in local text, and only the codes matched here
                // are named.
                let message =
                    koofr_text_not_shown("message", inner.message.as_deref().unwrap_or(""));
                return match code {
                    "NotFound" if status == 404 => {
                        ProviderError::NotFound(format!("Koofr: not found ({message})"))
                    }
                    // A rename or move onto a taken name (409).
                    "AlreadyExists" => ProviderError::AlreadyExists(format!(
                        "Koofr: the name is taken ({message})"
                    )),
                    "Forbidden" => ProviderError::PermissionDenied(format!(
                        "Koofr: access refused ({message})"
                    )),
                    "Unauthorized" => ProviderError::AuthenticationFailed(format!(
                        "Koofr: the app password was refused ({message})"
                    )),
                    _ => ProviderError::ServerError(format!(
                        "Koofr API error ({}): {}, {}",
                        status_text,
                        koofr_text_not_shown("code", code),
                        message
                    )),
                };
            }
        }

        ProviderError::ServerError(format!(
            "Koofr API error ({}): {}",
            status_text,
            koofr_text_not_shown("answer", body)
        ))
    }

    /// Check response status, returning Ok for success codes
    async fn check_response(resp: reqwest::Response) -> Result<reqwest::Response, ProviderError> {
        let status = resp.status();
        if status.is_success() || status.as_u16() == 303 {
            Ok(resp)
        } else if status.as_u16() == 401 {
            Err(ProviderError::AuthenticationFailed(
                "Invalid credentials. Generate an App Password at Koofr > Preferences > Password."
                    .into(),
            ))
        } else if status.as_u16() == 404 {
            Err(Self::parse_error(resp).await)
        } else if status.as_u16() == 429 {
            Err(ProviderError::ServerError(
                "Rate limit exceeded. Please retry later.".into(),
            ))
        } else {
            Err(Self::parse_error(resp).await)
        }
    }

    /// [`Self::check_response`] for the version reads and the restore: only
    /// a final 2xx carries version data or confirms a restore. A 303 that was
    /// not followed (no `Location`) is no answer, whatever its body looks like.
    async fn check_version_response(
        resp: reqwest::Response,
    ) -> Result<reqwest::Response, ProviderError> {
        if resp.status().as_u16() == 303 {
            return Err(ProviderError::ServerError(
                "Koofr answered the version request with a redirect that was not followed".into(),
            ));
        }
        Self::check_response(resp).await
    }

    fn normalize_path(path: &str) -> String {
        // Spaces are part of a name: ` a` and `a ` are not `a`.
        let path = path.replace('\\', "/");
        if path.is_empty() || path == "/" {
            return "/".into();
        }
        let p = if path.starts_with('/') {
            path
        } else {
            format!("/{}", path)
        };
        p.trim_end_matches('/').to_string()
    }

    fn resolve_path(&self, path: &str) -> String {
        if path.is_empty() || path == "." {
            return self.current_path.clone();
        }
        // The input's leading slash decides: normalize_path always prepends
        // one, so its result made every relative path absolute and skipped
        // the current_path join. It takes `\` for a separator, so a leading
        // one is the root too.
        if path.starts_with(['/', '\\']) {
            return Self::normalize_path(path);
        }
        let base = self.current_path.trim_end_matches('/');
        Self::normalize_path(&format!("{}/{}", base, path))
    }

    // A public URL is opaque. Only an exact path on this mount establishes
    // which links belong to the requested file.
    async fn links_for_path(&self, path: &str) -> Result<Vec<KoofrLink>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let url = format!("{}/mounts/{}/links", self.api_base(), self.mount_id);
        let resp = Self::check_response(self.get(&url).await?).await?;
        let response: KoofrLinksResponse = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse links: {}", e))
        })?;
        let resolved = self.resolve_path(path);
        Ok(response
            .links
            .into_iter()
            .filter(|link| link.path.as_deref() == Some(resolved.as_str()))
            .collect())
    }

    /// Split "/a/b/file.txt" → ("/a/b", "file.txt")
    fn split_path(path: &str) -> (&str, &str) {
        match path.rfind('/') {
            Some(0) => ("/", &path[1..]),
            Some(pos) => (&path[..pos], &path[pos + 1..]),
            None => ("/", path),
        }
    }

    /// Convert millisecond timestamp to human-readable date
    fn format_timestamp(ms: i64) -> Option<String> {
        if ms <= 0 {
            return None;
        }
        let secs = ms / 1000;
        chrono::DateTime::from_timestamp(secs, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%SZ").to_string())
    }

    fn file_to_entry(&self, file: &KoofrFile, parent_path: &str) -> RemoteEntry {
        let is_dir = file.file_type == "dir";
        let path = if parent_path == "/" {
            format!("/{}", file.name)
        } else {
            format!("{}/{}", parent_path, file.name)
        };

        let mut metadata = HashMap::new();
        if let Some(ref hash) = file.hash {
            metadata.insert("hash".to_string(), hash.clone());
        }
        if let Some(ref ct) = file.content_type {
            metadata.insert("content_type".to_string(), ct.clone());
        }

        RemoteEntry {
            name: file.name.clone(),
            path,
            is_dir,
            size: file.size.max(0) as u64,
            modified: Self::format_timestamp(file.modified),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            metadata,
            mime_type: file.content_type.clone(),
        }
    }
}

/// Koofr keeps every deleted item in its trash; its API purges the whole trash
/// or nothing, so AeroFTP does not purge a single item there yet. Shared with
/// the Koofr preset over WebDAV, whose deletes land in the same trash.
pub(crate) const KOOFR_TRASH_NOT_PURGED: &str =
    "Koofr keeps deleted items in its trash and AeroFTP cannot purge a single one there yet; empty it from Koofr to free the space";

impl KoofrProvider {
    fn apply_user(&mut self, user: &KoofrUser) {
        self.account_id = (!user.id.trim().is_empty()).then(|| user.id.clone());
        self.account_email = user.email.clone();
    }

    fn connected_account_id(&self) -> Option<&str> {
        if !self.connected {
            return None;
        }
        self.account_id
            .as_deref()
            .filter(|account_id| !account_id.trim().is_empty())
    }
}

#[async_trait]
impl StorageProvider for KoofrProvider {
    fn trash_left_unpurged(&self) -> Option<&'static str> {
        Some(KOOFR_TRASH_NOT_PURGED)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Koofr
    }

    fn display_name(&self) -> String {
        format!("Koofr ({})", self.config.email)
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self.connected_account_id()?;
        if self.mount_id.is_empty() {
            return None;
        }
        Some(serde_json::json!(["koofr", account_id, self.mount_id]).to_string())
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        let mut endpoint = crate::transfer_dag::EndpointIdentity::new(
            self.provider_type().to_string(),
            self.display_name(),
            self.account_email().unwrap_or_default(),
        );
        if let Some(account_id) = self.connected_account_id() {
            endpoint.account = serde_json::json!(["koofr", account_id]).to_string();
        }
        endpoint
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        koofr_log("Connecting");

        // 1. Verify credentials by fetching user info
        let resp = self.get(&self.api_url("/user")).await?;
        let resp = Self::check_response(resp).await?;
        let user_body = resp.text().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("Failed to read user body: {}", e))
        })?;

        // Byte counts only: the answers name the account (email, names).
        koofr_log(&format!("User response: {} bytes", user_body.len()));

        let user: KoofrUser = serde_json::from_str(&user_body).map_err(|e| {
            ProviderError::ConnectionFailed(format!(
                "Failed to parse user: {} (an answer of {} bytes, not shown)",
                super::json_parse_error(&e),
                user_body.len()
            ))
        })?;

        koofr_log(&format!(
            "Authenticated as {} {}",
            mask_credential(user.first_name.as_deref().unwrap_or("")),
            mask_credential(user.last_name.as_deref().unwrap_or(""))
        ));

        // 2. Get mounts and find primary
        let resp = self.get(&self.api_url("/mounts")).await?;
        let resp = Self::check_response(resp).await?;
        let body = resp.text().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("Failed to read mounts body: {}", e))
        })?;

        koofr_log(&format!("Mounts response: {} bytes", body.len()));

        // Try parsing as bare array first, then as wrapped { "mounts": [...] }
        let mounts: Vec<KoofrMount> = serde_json::from_str(&body)
            .or_else(|_| serde_json::from_str::<KoofrMountsResponse>(&body).map(|r| r.mounts))
            .map_err(|e| {
                ProviderError::ConnectionFailed(format!(
                    "Failed to parse mounts: {} (an answer of {} bytes, not shown)",
                    super::json_parse_error(&e),
                    body.len()
                ))
            })?;

        let primary = mounts
            .iter()
            .find(|m| m.is_primary == Some(true) && m.online)
            .or_else(|| mounts.iter().find(|m| m.online))
            .ok_or_else(|| {
                ProviderError::ConnectionFailed(
                    "No online mount found. Your Koofr storage may be offline.".into(),
                )
            })?;

        self.mount_id = primary.id.clone();

        // Fetch detailed mount info for accurate quota (list may omit spaceTotal/spaceUsed)
        // NOTE: Koofr API returns spaceTotal/spaceUsed in MiB: multiply by 1024*1024 for bytes
        const MIB: i64 = 1024 * 1024;
        let mount_detail_url = format!("{}/mounts/{}", self.api_base(), self.mount_id);
        match self.get(&mount_detail_url).await {
            Ok(resp) => {
                let detail_body = resp.text().await.unwrap_or_default();
                koofr_log(&format!(
                    "Mount detail response: {} bytes",
                    detail_body.len()
                ));

                // Try bare KoofrMount first, then raw Value extraction
                if let Ok(detail) = serde_json::from_str::<KoofrMount>(&detail_body) {
                    self.space_total = detail.space_total.unwrap_or(0) * MIB;
                    self.space_used = detail.space_used.unwrap_or(0) * MIB;
                } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(&detail_body) {
                    self.space_total =
                        val.get("spaceTotal").and_then(|v| v.as_i64()).unwrap_or(0) * MIB;
                    self.space_used =
                        val.get("spaceUsed").and_then(|v| v.as_i64()).unwrap_or(0) * MIB;
                } else {
                    koofr_log("Mount detail parse failed, using list values");
                    self.space_total = primary.space_total.unwrap_or(0) * MIB;
                    self.space_used = primary.space_used.unwrap_or(0) * MIB;
                }
                koofr_log(&format!(
                    "Quota after MiB→bytes: total={}, used={}",
                    self.space_total, self.space_used
                ));
            }
            Err(e) => {
                koofr_log(&format!(
                    "Mount detail fetch failed: {}, using list values",
                    e
                ));
                self.space_total = primary.space_total.unwrap_or(0) * MIB;
                self.space_used = primary.space_used.unwrap_or(0) * MIB;
            }
        }

        koofr_log(&format!(
            "Using mount '{}' (id={}, {:.1} GB / {:.1} GB)",
            primary.name,
            self.mount_id,
            self.space_used as f64 / 1_073_741_824.0,
            self.space_total as f64 / 1_073_741_824.0
        ));

        self.current_path = "/".into();
        self.apply_user(&user);
        self.connected = true;

        // 3. Open the start folder, or do not connect
        if let Some(initial) = self.config.initial_path.clone() {
            let folder = Self::normalize_path(&initial);
            if !folder.is_empty() && folder != "/" {
                if let Err(error) = self.cd(&folder).await {
                    let _ = self.disconnect().await;
                    return Err(super::start_folder_error(&folder, error));
                }
            }
        }

        koofr_log("Connected successfully");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.mount_id.clear();
        self.current_path = "/".into();
        self.account_id = None;
        self.account_email = None;
        koofr_log("Disconnected");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/mounts/{}/files/list?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        let resp = self.get(&url).await?;
        let resp = Self::check_response(resp).await?;
        let file_list: KoofrFileList = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse file list: {}", e))
        })?;

        let entries: Vec<RemoteEntry> = file_list
            .files
            .iter()
            .map(|f| self.file_to_entry(f, &resolved))
            .collect();

        // A listing does not move the current folder: `cd` does. Moved, a
        // relative path listed twice reached `docs/docs`.
        Ok(entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let target = self.resolve_path(path);

        // Verify directory exists
        let url = format!(
            "{}/mounts/{}/files/info?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&target)
        );
        let resp = self.get(&url).await?;
        let resp = Self::check_response(resp).await?;
        let info: KoofrFileInfo = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse file info: {}", e))
        })?;

        if info.file.file_type != "dir" {
            return Err(ProviderError::NotFound(format!(
                "'{}' is not a directory",
                target
            )));
        }

        self.current_path = target;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path == "/" {
            return Ok(());
        }
        let current = self.current_path.clone();
        let (parent, _) = Self::split_path(&current);
        self.current_path = if parent.is_empty() {
            "/".into()
        } else {
            parent.to_string()
        };
        Ok(())
    }

    fn download_was_refused(&self) -> bool {
        self.download_time.is_refused()
    }

    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        self.download_time.take(source_refused)
    }

    fn expect_moved_source(&mut self) {
        self.expects_moved_source = true;
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_with_size_hint(remote_path, local_path, None, on_progress)
            .await
    }

    async fn download_with_size_hint(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        self.download_time.begin();
        let mut source_refused = std::mem::take(&mut self.expects_moved_source);

        let mut on_progress = on_progress;

        let resolved = self.resolve_path(remote_path);
        let url = format!(
            "{}/mounts/{}/files/get?path={}",
            self.content_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        // PD-HTTP-2: concurrent-Range download behind a real strict 206 probe.
        // Koofr content auth is a static Basic header (no per-request nonce),
        // so it is safe to replay concurrently through the live client.
        if self.multi_thread_streams >= 2
            && !source_refused
            && !super::multi_thread::size_hint_rules_out_ranges(size_hint, self.multi_thread_cutoff)
        {
            let req = super::multi_thread::HttpRangeRequest {
                client: self.client.clone(),
                url: url.clone(),
                headers: vec![(AUTHORIZATION, self.auth_header()?)],
                local_path: local_path.to_string(),
                provider_type: ProviderType::Koofr,
                streams: self.multi_thread_streams,
                max_streams: KOOFR_MULTI_THREAD_MAX_STREAMS,
                cutoff: self.multi_thread_cutoff,
                known_size: size_hint,
            };
            match super::multi_thread::try_http_concurrent_range_download(req, on_progress).await {
                super::multi_thread::HttpRangeAttempt::Completed => return Ok(()),
                super::multi_thread::HttpRangeAttempt::Failed(e) => return Err(e),
                super::multi_thread::HttpRangeAttempt::Fallback(p) => on_progress = p,
                super::multi_thread::HttpRangeAttempt::Refused(p) => {
                    self.download_time.refused();
                    source_refused = true;
                    on_progress = p;
                }
            }
        }
        // The time a listing shows here is set by the client that uploaded, which
        // the response's Last-Modified need not repeat. Two readings around the
        // stream give the same value: if they agree, that is the object it read.
        let time_before = if source_refused {
            self.stat(remote_path)
                .await
                .ok()
                .and_then(|entry| entry.modified)
        } else {
            None
        };

        let request = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .build()
            .map_err(|e| ProviderError::TransferFailed(format!("Build request failed: {}", e)))?;

        let resp = send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::TransferFailed(format!("Download failed: {}", e)))?;

        if !resp.status().is_success() {
            return Err(Self::parse_error(resp).await);
        }

        // Streaming download
        use futures_util::StreamExt;

        let total_size = resp.content_length().unwrap_or(0);
        let mut stream = Box::pin(crate::transfer_dag::throttle::throttle_stream(
            resp.bytes_stream(),
            crate::transfer_dag::governor::TransferDirection::Download,
        ));
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Create file failed: {}", e)))?;
        let mut downloaded: u64 = 0;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_http_err(|e| ProviderError::TransferFailed(format!("Stream error: {}", e)))?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("Write error: {}", e)))?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = on_progress {
                cb(downloaded, total_size);
            }
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        if source_refused && time_before.is_some() {
            let time_after = self
                .stat(remote_path)
                .await
                .ok()
                .and_then(|entry| entry.modified);
            if time_after == time_before {
                self.download_time.read(time_after);
            }
        }
        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(remote_path);
        let url = format!(
            "{}/mounts/{}/files/get?path={}",
            self.content_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        let resp = self.get(&url).await?;
        if !resp.status().is_success() {
            return Err(Self::parse_error(resp).await);
        }

        response_bytes_with_limit(resp, MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(remote_path);
        let (parent, filename) = Self::split_path(&resolved);

        // Get file metadata
        let file_meta = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Cannot read file: {}", e)))?;
        let file_size = file_meta.len();

        // The body reports the bytes as they go out; 100 percent waits for
        // Koofr's answer (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
        progress.start();

        // Preserve modification time
        let modified_ms = std::fs::metadata(local_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let url = format!(
            "{}/mounts/{}/files/put?path={}&filename={}&autorename=true&overwrite=true&info=true{}",
            self.content_base(),
            self.mount_id,
            urlencoding::encode(parent),
            urlencoding::encode(filename),
            if modified_ms > 0 {
                format!("&modified={}", modified_ms)
            } else {
                String::new()
            }
        );

        // The executor no longer restarts this upload. The file is opened
        // once and each attempt streams that cursor. A connection refusal
        // before any byte is sent, and an HTTP 429, are retried.
        let auth = self.auth_header()?;
        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Open file failed: {e}")))?;
        let cursor = super::upload_cursor::SharedUploadCursor::from_tokio(file).await;
        let client = self.client.clone();
        let reporter = &progress;
        let resp = super::http_retry::send_rebuilt_async(
            || {
                let cursor = cursor.clone();
                let auth = auth.clone();
                let client = client.clone();
                let url = url.clone();
                async move {
                    let body = cursor
                        .attempt_body(reporter, file_size)
                        .await
                        .map_err(|e| {
                            ProviderError::TransferFailed(format!("Open file failed: {e}"))
                        })?;
                    Ok(client
                        .post(&url)
                        .header(AUTHORIZATION, auth)
                        .header(CONTENT_TYPE, "application/octet-stream")
                        .body(body))
                }
            },
            &HttpRetryConfig::default(),
            |error| {
                super::http_send_error(error, |error| {
                    ProviderError::TransferFailed(format!("Upload failed: {error}"))
                })
            },
            true,
        )
        .await?;

        if !resp.status().is_success() {
            return Err(Self::parse_error(resp).await);
        }

        progress.complete();

        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let (parent, folder_name) = Self::split_path(&resolved);

        let url = format!(
            "{}/mounts/{}/files/folder?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(parent)
        );

        #[derive(Serialize)]
        struct CreateFolder {
            name: String,
        }

        let resp = self
            .post_json(
                &url,
                &CreateFolder {
                    name: folder_name.to_string(),
                },
            )
            .await?;
        Self::check_response(resp).await?;
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/mounts/{}/files/remove?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        let resp = self.delete_req(&url).await?;
        Self::check_response(resp).await?;
        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        // `list` moves this session into the listed folder; the check must
        // not, or the delete and every later relative path would resolve
        // from inside the folder being removed (CodeRabbit on #979).
        let saved_current_path = self.current_path.clone();
        let checked = self.refuse_non_empty_dir(path).await;
        self.current_path = saved_current_path;
        checked?;
        // Koofr uses the same remove endpoint for files and directories
        self.delete(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // Koofr's remove endpoint handles recursive deletion
        self.delete(path).await
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        if from_resolved == to_resolved {
            return Ok(());
        }

        let (from_parent, _) = Self::split_path(&from_resolved);
        let (to_parent, to_name) = Self::split_path(&to_resolved);

        // If same parent directory → rename, otherwise → move
        if from_parent == to_parent {
            let url = format!(
                "{}/mounts/{}/files/rename?path={}",
                self.api_base(),
                self.mount_id,
                urlencoding::encode(&from_resolved)
            );

            #[derive(Serialize)]
            struct RenameRequest {
                name: String,
            }

            let resp = self
                .put_json(
                    &url,
                    &RenameRequest {
                        name: to_name.to_string(),
                    },
                )
                .await?;
            Self::check_response(resp).await?;
        } else {
            // Move to different directory
            let url = format!(
                "{}/mounts/{}/files/move?path={}",
                self.api_base(),
                self.mount_id,
                urlencoding::encode(&from_resolved)
            );

            #[derive(Serialize)]
            struct MoveRequest {
                #[serde(rename = "toMountId")]
                to_mount_id: String,
                #[serde(rename = "toPath")]
                to_path: String,
            }

            let resp = self
                .put_json(
                    &url,
                    &MoveRequest {
                        to_mount_id: self.mount_id.clone(),
                        to_path: to_resolved,
                    },
                )
                .await?;
            Self::check_response(resp).await?;
        }

        Ok(())
    }

    /// Koofr's rename and move refuse a taken name and offer no overwrite, so a
    /// replace sets the item at `to` aside, renames `from` in, and then deletes
    /// the one set aside, which Koofr keeps in its trash: see
    /// [`super::replace_by_setting_aside`].
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (from, to) = (self.resolve_path(from), self.resolve_path(to));
        super::replace_by_setting_aside(self, &from, &to).await
    }

    /// No: a replace sets the old item aside, so the name is empty for a
    /// moment. The callers that need atomicity (CLI `edit`, MCP
    /// `remote_edit`, the crypt marker paths) refuse before they write
    /// anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    /// Yes: the replace above renames the item at the destination aside,
    /// moves the new one in, and only then deletes the old one, which is
    /// what an edit's non-atomic opt-in needs.
    fn replace_sets_aside(&self) -> bool {
        true
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/mounts/{}/files/info?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        let resp = self.get(&url).await?;
        let resp = Self::check_response(resp).await?;
        let info: KoofrFileInfo = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse file info: {}", e))
        })?;

        let (parent, _) = Self::split_path(&resolved);
        Ok(self.file_to_entry(&info.file, parent))
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        let entry = self.stat(path).await?;
        Ok(entry.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        // Verify auth is still valid
        let resp = self.get(&self.api_url("/user/authenticated")).await?;
        if resp.status().as_u16() == 204 {
            Ok(())
        } else {
            Err(ProviderError::AuthenticationFailed(
                "Session expired".into(),
            ))
        }
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Koofr Cloud Storage: Mount: {}: {:.1} GB / {:.1} GB",
            self.mount_id,
            self.space_used as f64 / 1_073_741_824.0,
            self.space_total as f64 / 1_073_741_824.0,
        ))
    }

    // ─── Advanced Capabilities ───

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `/mounts/<id>/files/copy` implementation lives
        // on `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);

        let url = format!(
            "{}/mounts/{}/files/copy?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&from_resolved)
        );

        #[derive(Serialize)]
        struct CopyRequest {
            #[serde(rename = "toMountId")]
            to_mount_id: String,
            #[serde(rename = "toPath")]
            to_path: String,
        }

        let resp = self
            .put_json(
                &url,
                &CopyRequest {
                    to_mount_id: self.mount_id.clone(),
                    to_path: to_resolved,
                },
            )
            .await?;
        Self::check_response(resp).await?;
        Ok(())
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: false,
            supports_password: false,
            supports_permissions: false,
            available_permissions: vec![],
            supports_list_links: true,
            supports_revoke: true,
            max_expiration_secs: None,
        }
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!("{}/mounts/{}/links", self.api_base(), self.mount_id);

        #[derive(Serialize)]
        struct CreateLink {
            path: String,
        }

        let resp = self.post_json(&url, &CreateLink { path: resolved }).await?;

        let status = resp.status();
        if !status.is_success() && status.as_u16() != 201 {
            return Err(Self::parse_error(resp).await);
        }

        let link: KoofrLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("Failed to parse link: {}", e)))?;

        let _ = &options; // acknowledge options
        Ok(ShareLinkResult {
            url: link.public_url()?,
            password: None,
            expires_at: link.valid_to,
        })
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        self.links_for_path(path)
            .await?
            .into_iter()
            .map(|link| {
                Ok(ShareLinkInfo {
                    url: link.public_url()?,
                    id: link.id,
                    created_at: link.created,
                    expires_at: link.valid_to,
                    password_protected: link.has_password.unwrap_or(false),
                    permissions: None,
                })
            })
            .collect()
    }

    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        let links = self.links_for_path(path).await?;
        if links.is_empty() {
            return Err(ProviderError::NotFound(
                "No Koofr share link found for this path".into(),
            ));
        }
        for link in links {
            self.remove_share_link_by_id(path, &link.id).await?;
        }
        Ok(())
    }

    async fn remove_share_link_by_id(
        &mut self,
        _path: &str,
        link_id: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        // The id becomes a URL path segment.
        if !super::is_link_id(link_id) {
            return Err(ProviderError::InvalidPath(format!(
                "Not a Koofr link id: {link_id}"
            )));
        }
        let delete_url = format!(
            "{}/mounts/{}/links/{}",
            self.api_base(),
            self.mount_id,
            link_id
        );
        let resp = self.delete_req(&delete_url).await?;
        Self::check_response(resp).await?;
        Ok(())
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        // Refresh mount info: Koofr returns spaceTotal/spaceUsed in MiB
        const MIB: i64 = 1024 * 1024;
        let url = format!("{}/mounts/{}", self.api_base(), self.mount_id);
        let resp = self.get(&url).await?;
        let resp = Self::check_response(resp).await?;
        let body = resp.text().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to read mount response: {}", e))
        })?;
        koofr_log(&format!(
            "storage_info mount response: {} bytes",
            body.len()
        ));

        // Try typed parse first, then raw Value extraction
        if let Ok(mount) = serde_json::from_str::<KoofrMount>(&body) {
            self.space_total = mount.space_total.unwrap_or(0) * MIB;
            self.space_used = mount.space_used.unwrap_or(0) * MIB;
        } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
            self.space_total = val.get("spaceTotal").and_then(|v| v.as_i64()).unwrap_or(0) * MIB;
            self.space_used = val.get("spaceUsed").and_then(|v| v.as_i64()).unwrap_or(0) * MIB;
        } else {
            return Err(ProviderError::ServerError(format!(
                "Failed to parse mount info (an answer of {} bytes, not shown)",
                body.len()
            )));
        }

        let total = self.space_total.max(0) as u64;
        let used = self.space_used.max(0) as u64;

        Ok(StorageInfo {
            total,
            used,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);

        // Koofr /search?query= is substring on filename and ignores globs.
        // Strip glob chars for the broad server prefilter, then apply the
        // precise filter client-side via matches_find_pattern.
        let literal: String = pattern
            .chars()
            .filter(|c| !matches!(c, '*' | '?' | '[' | ']'))
            .collect();
        let server_query = if literal.is_empty() {
            ".".to_string()
        } else {
            literal
        };

        let url = format!(
            "{}/search?query={}&mountId={}&path={}&limit=256",
            self.api_base(),
            urlencoding::encode(&server_query),
            urlencoding::encode(&self.mount_id),
            urlencoding::encode(&resolved)
        );

        let resp = self.get(&url).await?;
        let resp = Self::check_response(resp).await?;
        let search: KoofrSearchResponse = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse search: {}", e))
        })?;

        let entries: Vec<RemoteEntry> = search
            .hits
            .iter()
            .filter(|hit| super::matches_find_pattern(&hit.name, pattern))
            .map(|hit| RemoteEntry {
                name: hit.name.clone(),
                path: hit.path.clone(),
                is_dir: hit.hit_type == "dir",
                size: hit.size.max(0) as u64,
                modified: Self::format_timestamp(hit.modified),
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                metadata: HashMap::new(),
                mime_type: hit.content_type.clone(),
            })
            .collect();

        Ok(entries)
    }

    fn supports_resume(&self) -> bool {
        true
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_time.begin();
        // Out of place this provider keeps no part: its downloads write
        // through `AtomicFile`, which removes its temporary when it fails. An
        // offset handed in out of place was measured on someone else's part
        // (a crash leftover, another server's download), and writing the
        // tail at it into the destination joined two files, or left a run of
        // zeros where the destination was missing. In place the destination
        // is the part, gone on from at `offset` as before.
        if !super::atomic_write::inplace_active() {
            return self.download(remote_path, local_path, on_progress).await;
        }
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(remote_path);
        let url = format!(
            "{}/mounts/{}/files/get?path={}",
            self.content_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        let range_value = HeaderValue::from_str(&format!("bytes={}-", offset))
            .map_err(|e| ProviderError::TransferFailed(format!("Invalid range: {}", e)))?;

        let request = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(RANGE, range_value)
            .build()
            .map_err(|e| ProviderError::TransferFailed(format!("Build request failed: {}", e)))?;

        let resp = send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                ProviderError::TransferFailed(format!("Resume download failed: {}", e))
            })?;

        if !resp.status().is_success() {
            return Err(Self::parse_error(resp).await);
        }

        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;

        let total_size = resp.content_length().unwrap_or(0) + offset;
        let mut stream = Box::pin(crate::transfer_dag::throttle::throttle_stream(
            resp.bytes_stream(),
            crate::transfer_dag::governor::TransferDirection::Download,
        ));

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Open file failed: {}", e)))?;

        let mut downloaded = offset;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_http_err(|e| ProviderError::TransferFailed(format!("Stream error: {}", e)))?;
            file.write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("Write error: {}", e)))?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = on_progress {
                cb(downloaded, total_size);
            }
        }
        file.flush()
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Flush error: {}", e)))?;

        Ok(())
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut result = HashMap::new();
        if let Some(hash) = entry.metadata.get("hash") {
            result.insert("koofr".to_string(), hash.clone());
        }
        Ok(result)
    }

    fn supports_versions(&self) -> bool {
        true
    }

    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/mounts/{}/files/versions?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        // Koofr names a file by its path only: the file is read before and
        // after its history, and a history read while the path changed
        // (another type, size, time or hash) is refused, never shown under
        // the current row of another file.
        let before = self.version_file_info(&resolved).await?;
        let resp = self.get(&url).await?;
        let resp = Self::check_version_response(resp).await?;
        let versions: KoofrVersionsResponse =
            serde_json::from_str(&super::version_listing_text(resp).await?).map_err(|e| {
                ProviderError::ServerError(format!(
                    "Failed to parse versions: {}",
                    super::json_parse_error(&e)
                ))
            })?;
        let after = self.version_file_info(&resolved).await?;
        let same_file = |f: &KoofrFile| (f.file_type.clone(), f.size, f.modified, f.hash.clone());
        if same_file(&before) != same_file(&after) {
            return Err(ProviderError::NotFound(format!(
                "{resolved} changed while its versions were read: list its versions again"
            )));
        }
        let (parent, _) = Self::split_path(&resolved);
        let file = self.file_to_entry(&after, parent);
        let mut rows = versions_in_dialog_order(versions.versions, &file);
        if let Some(current) = rows.first_mut() {
            current.id = koofr_current_id(&after);
        }
        Ok(rows)
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        // The Koofr content endpoint supports version downloads by appending
        // the version query parameter; the current row (`current`) is the
        // file without it, read the same way: a whole body only.
        let resolved = self.resolve_path(path);
        let mut url = format!(
            "{}/mounts/{}/files/get?path={}",
            self.content_base(),
            self.mount_id,
            urlencoding::encode(&resolved),
        );
        // The current row of a listing is bound to the file it showed: the
        // path is read only while it still holds that file, before and
        // after the body, so a write between the listing and the download,
        // or during it, saves nothing. A bare `current` is the file as it is
        // now, for a caller that asks for that.
        let listed = koofr_bound_current(version_id);
        let changed = |now: &KoofrFile| {
            ProviderError::NotFound(format!(
                "{resolved} is no longer the file whose versions were listed (it was written \
                 again, now {} bytes): list its versions again",
                now.size
            ))
        };
        if let Some(listed) = listed {
            // Size and time alone do not bind a row: another file of the
            // same size written in the same second would pass. Without a
            // hash, in the row or now, the file read cannot be told apart.
            let now = self.version_file_info(&resolved).await?;
            if !koofr_state_has_hash(listed) || now.hash.as_deref().is_none_or(str::is_empty) {
                return Err(ProviderError::TransferFailed(format!(
                    "Koofr names no hash for {resolved}, so the file read could not be bound to \
                     the row listed: nothing was saved, download the current file instead"
                )));
            }
            if koofr_file_state(&now) != listed {
                return Err(changed(&now));
            }
        } else if version_id != super::CURRENT_VERSION_ID {
            url.push_str(&format!("&version={}", urlencoding::encode(version_id)));
        }

        let request = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .build()
            .map_err(|e| {
                ProviderError::TransferFailed(format!("Build request failed: {}", e.without_url()))
            })?;

        let resp = send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                ProviderError::TransferFailed(format!(
                    "Download version failed: {}",
                    e.without_url()
                ))
            })?;

        if !resp.status().is_success() {
            return Err(Self::parse_error(resp).await);
        }

        super::require_whole_version_body(&resp, "Download version failed")?;
        use futures_util::StreamExt;

        let mut stream = Box::pin(crate::transfer_dag::throttle::throttle_stream(
            resp.bytes_stream(),
            crate::transfer_dag::governor::TransferDirection::Download,
        ));
        // A bound current row is checked only once its bytes are read, so it
        // is always staged, `--inplace` or not: written in place, bytes that
        // are not the row's would already have replaced the destination.
        let inplace = super::atomic_write::inplace_active() && listed.is_none();
        let mut atomic = super::atomic_write::AtomicFile::new_in(local_path, inplace)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Create file failed: {}", e)))?;

        // Koofr's hash is the MD5 of the content (live 2026-11-20: a 25-byte
        // upload listed `c792...4049`, its md5sum): the bytes read are the
        // listed row's only if their MD5 is its hash. The path read the same
        // before and after the body can still have held another file while
        // it was read (A, then B, then A again).
        use md5::{Digest, Md5};
        let mut digest = Md5::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(format!("Stream error: {}", e.without_url()))
            })?;
            digest.update(&chunk);
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("Write error: {}", e)))?;
        }
        if let Some(listed) = listed {
            let now = self.version_file_info(&resolved).await?;
            if koofr_file_state(&now) != listed {
                // Dropped uncommitted: the destination stays as it was.
                return Err(changed(&now));
            }
            let read = digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            let hash = listed.splitn(3, '.').nth(2).unwrap_or_default();
            if !read.eq_ignore_ascii_case(hash) {
                return Err(ProviderError::NotFound(format!(
                    "{resolved} held another file while it was read (its bytes are not the \
                     listed row's): nothing was saved, list its versions again"
                )));
            }
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        Ok(())
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if version_id == super::CURRENT_VERSION_ID || koofr_bound_current(version_id).is_some() {
            return Err(ProviderError::NotSupported(
                "This is already the current version".into(),
            ));
        }
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/mounts/{}/files/versions/change?path={}&version={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(&resolved),
            urlencoding::encode(version_id)
        );

        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        let resp = self
            .post_json(&url, &serde_json::json!({}))
            .await
            .map_err(|e| super::sent_change_unconfirmed(e, &format!("the restore of {path}")))?;
        if let Some(unknown) =
            super::gateway_left_unknown(resp.status(), &format!("the restore of {path}"))
        {
            return Err(unknown);
        }
        // Only a final success goes to the confirmation: a redirect that was
        // not followed (a 303 without a Location) is no answer to it.
        Self::check_version_response(resp).await?;
        super::confirm_version_restored(self, path, Some(&selected)).await
    }

    fn supports_delta_sync(&self) -> bool {
        true
    }

    async fn read_range(
        &mut self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/mounts/{}/files/get?path={}",
            self.content_base(),
            self.mount_id,
            urlencoding::encode(&resolved)
        );

        // len == 0 has no range, and offset + len - 1 must not wrap: a wrapped
        // end makes an invalid Range header that servers ignore, turning a
        // bounded probe into a full-body download.
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset.checked_add(len - 1).ok_or_else(|| {
            ProviderError::TransferFailed("read_range end overflows u64".to_string())
        })?;
        let range_value = HeaderValue::from_str(&format!("bytes={}-{}", offset, end))
            .map_err(|e| ProviderError::TransferFailed(format!("Invalid range: {}", e)))?;

        let request = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(RANGE, range_value)
            .build()
            .map_err(|e| ProviderError::TransferFailed(format!("Build request failed: {}", e)))?;

        let resp = send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_err(super::multi_thread::range_read_error)?;

        if !resp.status().is_success() {
            return Err(Self::parse_error(resp).await);
        }

        // The caller writes what comes back at the offset it asked for, so a
        // whole file answered to a ranged request would put the head of the
        // object there and still add up to the right length, and a 206 that
        // does not name its window would do the same with a success code.
        super::ranged_read_window(resp, offset, len, "Koofr range read", path).await
    }

    fn transfer_optimization_hints(&self) -> TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on this Koofr native-API path.
        //
        // The Koofr REST API exposes upload via
        // `PUT /content/api/v2/mounts/<mount>/files/put?path=…` as a
        // single-shot streaming PUT against the content endpoint. There
        // is no documented chunked append/commit endpoint, no resumable
        // session URL, and no per-chunk offset write primitive. Real
        // file-level parallelism for Koofr customers comes from the
        // WebDAV gateway, which `WebDavProvider` already covers with
        // its Nextcloud-style chunked upload trait wiring (when the
        // host is detected as a Nextcloud-compatible endpoint - see
        // `is_nextcloud_for_dav()` in webdav.rs). For Koofr's own native
        // gateway (`app.koofr.net`) the gateway returns single-PUT
        // semantics, so no per-part fan-out is feasible.
        //
        // The legacy upload() path already streams the body via
        // `tokio_util::io::ReaderStream` so large files do not pin RAM.
        // We leave `supports_multipart=false` and let the runner pick
        // the legacy single-stream path.
        TransferOptimizationHints {
            supports_resume_download: true,
            // The Koofr content endpoint honours HTTP Range (used by
            // `read_range` and, after a live strict 206 probe, by the
            // PD-HTTP-2 concurrent-Range download path).
            supports_range_download: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("koofr".to_string()),
            supports_delta_sync: true,
            ..Default::default()
        }
    }

    fn set_multi_thread_download(&mut self, streams: usize, cutoff_bytes: u64) {
        self.multi_thread_streams = streams.clamp(1, KOOFR_MULTI_THREAD_MAX_STREAMS);
        self.multi_thread_cutoff = cutoff_bytes;
    }

    fn planned_download_segments(&self, file_size: u64) -> usize {
        // No provider floor: the explicit cutoff applies as-is. The live
        // single-file gate runs inside the shared HTTP helper with the same
        // planner inputs.
        crate::provider_transfer_executor::plan_segment_count(
            file_size,
            self.multi_thread_streams,
            KOOFR_MULTI_THREAD_MAX_STREAMS,
            crate::provider_transfer_executor::SegmentCutoff::Explicit(self.multi_thread_cutoff),
            0,
        )
    }
}

// ─── Koofr-specific operations (exposed via Tauri commands) ───

impl KoofrProvider {
    /// The file at `resolved` for the versions paths: its info answer, read
    /// up to the listing cap like the history it is combined with.
    async fn version_file_info(&self, resolved: &str) -> Result<KoofrFile, ProviderError> {
        let url = format!(
            "{}/mounts/{}/files/info?path={}",
            self.api_base(),
            self.mount_id,
            urlencoding::encode(resolved)
        );
        let resp = self.get(&url).await?;
        let resp = Self::check_version_response(resp).await?;
        let info: KoofrFileInfo = serde_json::from_str(&super::version_listing_text(resp).await?)
            .map_err(|e| {
            ProviderError::ServerError(format!(
                "Failed to parse file info: {}",
                super::json_parse_error(&e)
            ))
        })?;
        Ok(info.file)
    }

    /// List trash items
    pub async fn list_trash(&self) -> Result<Vec<KoofrTrashFile>, ProviderError> {
        let url = format!("{}/trash?pageSize=1000", self.api_base());
        let resp = self.get(&url).await?;
        let resp = Self::check_response(resp).await?;
        let trash: KoofrTrashResponse = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse trash: {}", e))
        })?;
        Ok(trash.files)
    }

    /// Restore files from trash
    pub async fn restore_from_trash(
        &self,
        files: Vec<(String, String)>, // (mount_id, path) pairs
    ) -> Result<(), ProviderError> {
        let url = format!("{}/trash/undelete", self.api_base());

        #[derive(Serialize)]
        struct UndeleteRequest {
            files: Vec<UndeleteFile>,
        }
        #[derive(Serialize)]
        struct UndeleteFile {
            #[serde(rename = "mountId")]
            mount_id: String,
            path: String,
        }

        let body = UndeleteRequest {
            files: files
                .into_iter()
                .map(|(m, p)| UndeleteFile {
                    mount_id: m,
                    path: p,
                })
                .collect(),
        };

        let resp = self.post_json(&url, &body).await?;
        Self::check_response(resp).await?;
        Ok(())
    }

    /// Empty trash permanently
    pub async fn empty_trash(&self) -> Result<(), ProviderError> {
        let url = format!("{}/trash", self.api_base());
        let resp = self.delete_req(&url).await?;
        Self::check_response(resp).await?;
        Ok(())
    }
}

// ─── Tauri Commands ───

#[derive(Serialize)]
pub struct KoofrTrashEntry {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub deleted: String,
    pub content_type: Option<String>,
    pub mount_id: String,
}

#[tauri::command]
pub async fn koofr_list_trash(
    state: tauri::State<'_, crate::provider_commands::ProviderState>,
) -> Result<Vec<KoofrTrashEntry>, String> {
    let mut guard = state.provider.lock().await;
    let provider = guard.as_mut().ok_or("Not connected")?;
    let koofr = crate::crypt_overlay_provider::concrete_provider_mut(&mut **provider)
        .as_any_mut()
        .downcast_mut::<KoofrProvider>()
        .ok_or("Not a Koofr connection")?;

    let default_mount = koofr.mount_id.clone();
    let files = koofr.list_trash().await.map_err(|e| e.to_string())?;
    let mut entries: Vec<KoofrTrashEntry> = files
        .into_iter()
        .map(|f| KoofrTrashEntry {
            name: f.name,
            path: f.path,
            size: f.size.max(0) as u64,
            deleted: KoofrProvider::format_timestamp(f.deleted).unwrap_or_else(|| "Unknown".into()),
            content_type: f.content_type,
            mount_id: f.mount_id.unwrap_or_else(|| default_mount.clone()),
        })
        .collect();
    // Decode only the display name when a crypt overlay is live; path/mount_id are
    // kept raw so restore round-trips the exact tokens. No-op when Crypt is off.
    for entry in &mut entries {
        // The Koofr trash API does not report entry type, so decode as a file leaf
        // (is_dir = false): correct for standard/AeroCrypt names (type-agnostic) and
        // for rclone off-mode file leaves; an off-mode directory simply fails the
        // suffix decode and is left verbatim (decode-or-passthrough), never garbled.
        if let Some(plain) = crate::crypt_overlay_provider::decode_overlay_trash_name(
            &mut **provider,
            &entry.name,
            false,
        ) {
            entry.name = plain;
        }
    }
    Ok(entries)
}

#[tauri::command]
pub async fn koofr_restore_trash(
    state: tauri::State<'_, crate::provider_commands::ProviderState>,
    files: Vec<(String, String)>,
) -> Result<(), String> {
    let mut guard = state.provider.lock().await;
    let provider = guard.as_mut().ok_or("Not connected")?;
    let koofr = crate::crypt_overlay_provider::concrete_provider_mut(&mut **provider)
        .as_any_mut()
        .downcast_mut::<KoofrProvider>()
        .ok_or("Not a Koofr connection")?;

    koofr
        .restore_from_trash(files)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn koofr_empty_trash(
    state: tauri::State<'_, crate::provider_commands::ProviderState>,
) -> Result<(), String> {
    let mut guard = state.provider.lock().await;
    let provider = guard.as_mut().ok_or("Not connected")?;
    let koofr = crate::crypt_overlay_provider::concrete_provider_mut(&mut **provider)
        .as_any_mut()
        .downcast_mut::<KoofrProvider>()
        .ok_or("Not a Koofr connection")?;

    koofr.empty_trash().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Koofr,
            "/opened",
            |path| provider.resolve_path(path),
        );
    }

    fn identity_test_provider() -> KoofrProvider {
        KoofrProvider::new(KoofrConfig {
            email: "shared@example.test".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
        })
    }

    fn connect_account_for_test(provider: &mut KoofrProvider, account_id: &str) {
        provider.connected = true;
        provider.mount_id = "mount-a".into();
        let user: KoofrUser = serde_json::from_value(serde_json::json!({
            "id": account_id,
            "email": "shared@example.test"
        }))
        .unwrap();
        provider.apply_user(&user);
    }

    #[tokio::test]
    async fn koofr_identity_uses_user_id_not_email() {
        let mut provider = identity_test_provider();
        assert!(provider.sync_namespace_identity().is_none());

        connect_account_for_test(&mut provider, "user-a");
        let stable = serde_json::json!(["koofr", "user-a", "mount-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert!(!stable.contains("shared@example.test"));

        connect_account_for_test(&mut provider, "user-a");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        let budget = provider.endpoint_identity();
        provider.mount_id = "mount-b".into();
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert_eq!(provider.endpoint_identity(), budget);
        provider.mount_id = "mount-a".into();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        connect_account_for_test(&mut provider, "user-b");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        let user: KoofrUser = serde_json::from_value(serde_json::json!({
            "email": "fallback@example.test"
        }))
        .unwrap();
        provider.apply_user(&user);
        assert!(provider.sync_namespace_identity().is_none());

        provider.disconnect().await.unwrap();
        assert!(provider.account_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
    }

    #[tokio::test]
    async fn koofr_failed_reconnect_clears_identity_and_retry_uses_new_account() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let stage = Arc::new(Mutex::new(1usize));
        let current = stage.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let current = current.clone();
            async move {
                let stage = *current.lock().unwrap();
                match (uri.path(), stage) {
                    ("/user", 1) => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"user-a","email":"shared@example.test"}"#,
                    )
                        .into_response(),
                    ("/user", _) => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"user-b","email":"shared@example.test"}"#,
                    )
                        .into_response(),
                    ("/mounts", 2) => {
                        (axum::http::StatusCode::UNAUTHORIZED, "expired").into_response()
                    }
                    ("/mounts", _) => (
                        axum::http::StatusCode::OK,
                        r#"[{"id":"m","name":"Main","isPrimary":true,"online":true}]"#,
                    )
                        .into_response(),
                    ("/mounts/m", _) => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"m","name":"Main","isPrimary":true,"online":true}"#,
                    )
                        .into_response(),
                    _ => (axum::http::StatusCode::NOT_FOUND, "unexpected").into_response(),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = identity_test_provider();
        provider.api_base_override = Some(origin);

        provider.connect().await.unwrap();
        assert!(provider.sync_namespace_identity().is_some());
        *stage.lock().unwrap() = 2;
        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_email().is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.endpoint_identity().account.is_empty());

        *stage.lock().unwrap() = 3;
        provider.connect().await.unwrap();
        server.abort();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(
                serde_json::json!(["koofr", "user-b", "m"])
                    .to_string()
                    .as_str()
            )
        );
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
    }

    /// Requested 265: a start folder that is missing, or is a file, connected
    /// at the root without a word, and the next write went there.
    #[tokio::test]
    async fn a_start_folder_that_does_not_open_refuses_the_connect() {
        let app =
            axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
                let asked = uri.query().unwrap_or_default().to_string();
                let (status, body) = match uri.path() {
                    "/user" => (200, r#"{"id":"user-a","email":"shared@example.test"}"#),
                    "/mounts" => (
                        200,
                        r#"[{"id":"m","name":"Main","isPrimary":true,"online":true}]"#,
                    ),
                    "/mounts/m" => (
                        200,
                        r#"{"id":"m","name":"Main","isPrimary":true,"online":true}"#,
                    ),
                    "/mounts/m/files/info" if asked == "path=%2Ftarget" => {
                        (200, r#"{"name":"target","type":"dir"}"#)
                    }
                    "/mounts/m/files/info" if asked == "path=%2Fnotes.txt" => {
                        (200, r#"{"name":"notes.txt","type":"file","size":3}"#)
                    }
                    _ => (
                        404,
                        r#"{"error":{"code":"NotFound","message":"File not found"}}"#,
                    ),
                };
                (axum::http::StatusCode::from_u16(status).unwrap(), body)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = identity_test_provider();
        provider.api_base_override = Some(origin);

        provider.config.initial_path = Some("/target".into());
        let opened = provider.connect().await;
        assert!(opened.is_ok(), "setup, a folder that is there: {opened:?}");
        assert_eq!(provider.current_path, "/target", "setup");

        for folder in ["/missing", "/notes.txt"] {
            provider.config.initial_path = Some(folder.into());
            let outcome = provider.connect().await;
            super::super::assert_start_folder_refused(&outcome, &provider, folder);
            assert!(provider.account_email().is_none(), "{folder}");
        }
    }

    /// Koofr lists only past versions, oldest first; the versions dialog
    /// reads row 0 as the current one, so the file comes first.
    #[test]
    fn koofr_versions_come_back_after_the_file_newest_first() {
        let listed: Vec<super::KoofrVersion> = serde_json::from_str(
            r#"[{"id":"k1","modified":1794841119000,"size":7},
                {"id":"k2","modified":1794841133000,"size":11}]"#,
        )
        .expect("parse");
        let mut file = super::RemoteEntry::directory("v.txt".into(), "/v.txt".into());
        file.is_dir = false;
        file.size = 16;
        let versions = super::versions_in_dialog_order(listed, &file);
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, [super::super::CURRENT_VERSION_ID, "k2", "k1"]);
        assert_eq!(versions[0].size, 16);
    }

    #[test]
    fn a_name_keeps_its_leading_and_trailing_spaces() {
        // A name with a leading or trailing space is a name of its own, and a
        // name of spaces only is not the current folder.
        assert_eq!(super::KoofrProvider::normalize_path("/ a"), "/ a");
        assert_eq!(super::KoofrProvider::normalize_path("/a /b "), "/a /b ");
        let mut p = super::KoofrProvider::new(super::KoofrConfig {
            email: "user@example.com".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
        });
        p.current_path = "/Cloud".to_string();
        assert_eq!(p.resolve_path("   "), "/Cloud/   ");
        assert_eq!(p.resolve_path(" a"), "/Cloud/ a");
        assert_eq!(p.resolve_path("/a "), "/a ");
        // A leading backslash is the root, as normalize_path reads it.
        assert_eq!(p.resolve_path("\\docs\\a "), "/docs/a ");
        assert_eq!(p.resolve_path("sub\\a"), "/Cloud/sub/a");
        // A relative path joins the current folder.
        assert_eq!(p.resolve_path("child"), "/Cloud/child");
    }

    #[test]
    fn probe_contract_koofr_does_not_erase_http_failures() {
        let body = r#"{"error":{"code":"NotFound","message":"missing"}}"#;
        for status in [403, 429, 500] {
            let error = KoofrProvider::classify_koofr_error(status, body);
            assert!(
                !matches!(error, ProviderError::NotFound(_)),
                "HTTP {status}: {error:?}"
            );
        }
        assert!(matches!(
            KoofrProvider::classify_koofr_error(404, body),
            ProviderError::NotFound(_)
        ));
        assert!(!matches!(
            KoofrProvider::classify_koofr_error(404, "<html>proxy error</html>"),
            ProviderError::NotFound(_)
        ));
    }

    /// A byte cut inside a multibyte character panics: masking must cut on a
    /// character boundary (an email or a name is not always ASCII).
    #[test]
    fn mask_credential_never_splits_a_character() {
        for value in [
            "aaé@example.com",
            "ééé@x.it",
            "abécdef",
            "日本語テスト",
            "a😀b@x",
        ] {
            let masked = mask_credential(value);
            assert!(masked.contains("***"), "{value} -> {masked}");
        }
    }

    /// Upload a 300 KB file through `files/put` to a local fixture answering
    /// `status`; returns the outcome and the progress updates.
    async fn upload_against_fixture(status: u16) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![Route::post(
            "/mounts/m1/files/put",
            status,
            r#"{"name":"f.bin","size":307200}"#,
        )])
        .await;
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "user@example.com".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
        });
        provider.content_base_override = Some(base);
        provider.mount_id = "m1".to_string();
        provider.connected = true;
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.bin", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// `files/put` streams the file: the bar follows the bytes going out and
    /// reaches 100 only on Koofr's success answer. It used to report 0, then
    /// the total after the response.
    #[tokio::test]
    async fn upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) = upload_against_fixture(200).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) = upload_against_fixture(500).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    #[test]
    fn multi_thread_cutoff_has_no_provider_floor() {
        // R21: Koofr honors the caller's cutoff as-is (no 1 MiB floor), so
        // `--multi-thread-cutoff 500K` works again like before #905.
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "user@example.com".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
        });
        assert_eq!(provider.multi_thread_cutoff_floor(), 0);
        provider.set_multi_thread_download(4, 500 * 1024);
        assert_eq!(provider.multi_thread_cutoff, 500 * 1024);
    }

    #[test]
    fn test_normalize_path() {
        assert_eq!(KoofrProvider::normalize_path(""), "/");
        assert_eq!(KoofrProvider::normalize_path("/"), "/");
        assert_eq!(KoofrProvider::normalize_path("foo"), "/foo");
        assert_eq!(KoofrProvider::normalize_path("/foo/"), "/foo");
        assert_eq!(KoofrProvider::normalize_path("/a/b/c"), "/a/b/c");
        assert_eq!(KoofrProvider::normalize_path("a\\b\\c"), "/a/b/c");
    }

    #[test]
    fn test_split_path() {
        assert_eq!(KoofrProvider::split_path("/file.txt"), ("/", "file.txt"));
        assert_eq!(
            KoofrProvider::split_path("/a/b/file.txt"),
            ("/a/b", "file.txt")
        );
        assert_eq!(KoofrProvider::split_path("/a/b"), ("/a", "b"));
        assert_eq!(KoofrProvider::split_path("file.txt"), ("/", "file.txt"));
    }

    /// Koofr refuses a rename or move onto a taken name with 409 and the
    /// body code `AlreadyExists`, which became a ServerError (CLI exit 99,
    /// live on 2026-09-26) instead of AlreadyExists (exit 9).
    #[test]
    fn a_taken_name_is_already_exists() {
        let taken = r#"{"error":{"code":"AlreadyExists","message":"File already exists"}}"#;
        assert!(matches!(
            KoofrProvider::classify_koofr_error(409, taken),
            ProviderError::AlreadyExists(_)
        ));
    }

    /// A window the connection drops is resumed from its mark: a request with
    /// no answer and a body cut halfway were both `TransferFailed`, which
    /// failed the download.
    #[tokio::test]
    async fn a_window_the_connection_drops_is_recoverable() {
        super::super::multi_thread::window_server::assert_a_dropped_window_is_recoverable(|addr| {
            let mut provider = KoofrProvider::new(KoofrConfig {
                email: "u@example.com".to_string(),
                password: secrecy::SecretString::from("p".to_string()),
                initial_path: None,
            });
            provider.connected = true;
            provider.mount_id = "M".to_string();
            provider.content_base_override = Some(format!("http://{addr}"));
            Box::new(provider)
        })
        .await;
    }

    /// A refusal is read under the listing cap: an answer longer than the
    /// cap is not buffered whole, and none of it reaches the error.
    #[tokio::test]
    async fn an_oversized_refusal_is_not_buffered_into_the_error() {
        let message = "x".repeat(9 * 1024 * 1024);
        let body = format!(r#"{{"error":{{"code":"Forbidden","message":"{message}"}}}}"#);
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            async move { (axum::http::StatusCode::FORBIDDEN, body) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.content_base_override = Some(format!("http://{addr}"));
        let err = provider.list_versions("/f.txt").await.expect_err("refused");
        assert!(
            err.to_string().len() < 4096,
            "{} bytes",
            err.to_string().len()
        );
        // The capped read keeps none of the body, so its Forbidden code is
        // not read: a read of the whole body would classify it as a denial.
        assert!(
            matches!(&err, ProviderError::ServerError(m) if m.contains("403")),
            "{err:?}"
        );
    }

    /// A mount answer that does not parse is reported by its length: the
    /// answer names the account, and none of it reaches the error.
    #[tokio::test]
    async fn a_mount_answer_that_does_not_parse_is_not_shown() {
        let app = axum::Router::new().fallback(axum::routing::any(|| async {
            "<html>owner SENTINEL.user@example.com quota</html>"
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        let err = provider.storage_info().await.expect_err("unparsed");
        let text = err.to_string();
        assert!(
            text.contains("not shown") && !text.contains("SENTINEL"),
            "{text}"
        );
    }

    /// The current row is bound to the file the listing read: a write at the
    /// path after the listing, or while the body is read, saves nothing and
    /// leaves the destination as it was.
    #[tokio::test]
    async fn a_current_row_written_after_the_listing_or_during_the_download_saves_nothing() {
        use std::sync::{Arc, Mutex};
        for sizes in [vec![9u64], vec![4, 9]] {
            let answers = Arc::new(Mutex::new(std::collections::VecDeque::from(sizes.clone())));
            let gets = Arc::new(Mutex::new(0usize));
            let (queue, got) = (answers.clone(), gets.clone());
            let app = axum::Router::new().fallback(axum::routing::any(
                move |uri: axum::http::Uri| {
                    let (queue, got) = (queue.clone(), got.clone());
                    async move {
                        match uri.path() {
                            "/mounts/M/files/info" => {
                                let size = queue.lock().unwrap().pop_front().unwrap_or(9);
                                format!(
                                    r#"{{"name":"a.txt","type":"file","modified":1794841200000,"size":{size},"hash":"h{size}"}}"#
                                )
                            }
                            "/mounts/M/files/get" => {
                                *got.lock().unwrap() += 1;
                                "live".to_string()
                            }
                            _ => String::new(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = KoofrProvider::new(KoofrConfig {
                email: "u@example.com".to_string(),
                password: secrecy::SecretString::from("p".to_string()),
                initial_path: None,
            });
            provider.connected = true;
            provider.mount_id = "M".to_string();
            provider.api_base_override = Some(format!("http://{addr}"));
            provider.content_base_override = Some(format!("http://{addr}"));
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("a.txt");
            std::fs::write(&out, "before").unwrap();
            let listed = "4.1794841200000.h4:current";
            let outcome = provider
                .download_version("/a.txt", listed, out.to_str().unwrap())
                .await;
            assert!(
                matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("no longer the file")),
                "{sizes:?} {outcome:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&out).unwrap(),
                "before",
                "{sizes:?}"
            );
            // Written after the listing: not even read.
            let expected_gets = if sizes.len() == 1 { 0 } else { 1 };
            assert_eq!(*gets.lock().unwrap(), expected_gets, "{sizes:?}");
        }
    }

    /// The path holds the listed file before and after the body but another
    /// one while it is read (A, B, A): the bytes are not the listed row's
    /// (their MD5 is not its hash), so nothing is saved; the listed bytes
    /// are saved.
    #[tokio::test]
    async fn a_current_row_whose_bytes_are_not_its_hash_saves_nothing() {
        current_row_downloads_keep_the_destination_unless_the_hash_matches().await;
    }

    /// With `--inplace` the bound current row is still staged: bytes whose
    /// MD5 is not the row's hash leave the destination as it was, where a
    /// write in place had already replaced it when the check refused them.
    /// Alone in a child process: the in-place switch is process wide.
    #[test]
    fn a_current_row_not_its_hash_leaves_the_destination_in_place_mode_too() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::koofr::tests::a_current_row_not_its_hash_leaves_the_destination_in_place_mode_too",
        ) {
            return;
        }
        super::super::atomic_write::set_inplace_mode(true);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(current_row_downloads_keep_the_destination_unless_the_hash_matches());
    }

    async fn current_row_downloads_keep_the_destination_unless_the_hash_matches() {
        use md5::{Digest, Md5};
        let listed_hash: String = Md5::digest(b"abcd")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        for (served, saved) in [("wxyz", "before"), ("abcd", "abcd")] {
            let hash = listed_hash.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |uri: axum::http::Uri| {
                    let hash = hash.clone();
                    async move {
                        match uri.path() {
                            "/mounts/M/files/info" => format!(
                                r#"{{"name":"a.txt","type":"file","modified":1794841200000,"size":4,"hash":"{hash}"}}"#
                            ),
                            "/mounts/M/files/get" => served.to_string(),
                            _ => String::new(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = KoofrProvider::new(KoofrConfig {
                email: "u@example.com".to_string(),
                password: secrecy::SecretString::from("p".to_string()),
                initial_path: None,
            });
            provider.connected = true;
            provider.mount_id = "M".to_string();
            provider.api_base_override = Some(format!("http://{addr}"));
            provider.content_base_override = Some(format!("http://{addr}"));
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("a.txt");
            std::fs::write(&out, "before").unwrap();
            let id = format!("4.1794841200000.{listed_hash}:current");
            let outcome = provider
                .download_version("/a.txt", &id, out.to_str().unwrap())
                .await;
            server.abort();
            assert_eq!(outcome.is_ok(), served == "abcd", "{served}: {outcome:?}");
            assert_eq!(std::fs::read_to_string(&out).unwrap(), saved, "{served}");
        }
    }

    /// Koofr has no file id: a history read while the file at the path
    /// changed is refused, a stable file lists its history under itself.
    #[tokio::test]
    async fn a_koofr_history_read_while_the_file_changed_is_refused() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let infos = std::sync::Arc::new(AtomicUsize::new(0));
        let count = infos.clone();
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            let count = count.clone();
            async move {
                let query = uri.query().unwrap_or("").to_string();
                match uri.path() {
                    "/mounts/M/files/versions" => {
                        r#"{"versions":[{"id":"k1","modified":1794841119000,"size":7}]}"#.to_string()
                    }
                    "/mounts/M/files/info" => {
                        let n = count.fetch_add(1, Ordering::SeqCst);
                        // `/r.txt` is replaced between the two reads.
                        let size = if query.contains("r.txt") && n > 0 { 9 } else { 4 };
                        format!(
                            r#"{{"name":"x","type":"file","modified":1794841200000,"size":{size},"hash":"h{size}"}}"#
                        )
                    }
                    _ => String::new(),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.content_base_override = Some(format!("http://{addr}"));

        let replaced = provider.list_versions("/r.txt").await;
        assert!(
            matches!(&replaced, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{replaced:?}"
        );
        infos.store(0, Ordering::SeqCst);
        let stable = provider.list_versions("/s.txt").await.expect("history");
        let rows: Vec<(&str, u64)> = stable.iter().map(|v| (v.id.as_str(), v.size)).collect();
        assert_eq!(rows[1..], [("k1", 7)]);
        assert_eq!(rows[0].1, 4);
        // The current row is bound to the file read: its size, time and hash.
        assert!(
            super::koofr_bound_current(rows[0].0).is_some_and(|state| state.starts_with("4.")),
            "{rows:?}"
        );
        assert_eq!(infos.load(Ordering::SeqCst), 2);
    }

    /// A current row listed without a hash binds nothing a same-size
    /// replacement written in the same second would not also match: its
    /// download is refused before any byte is read, and the destination
    /// stays as it was.
    #[tokio::test]
    async fn a_current_row_without_a_hash_is_not_downloaded() {
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = gets.clone();
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            let count = count.clone();
            async move {
                match uri.path() {
                    "/mounts/M/files/versions" => r#"{"versions":[]}"#.to_string(),
                    "/mounts/M/files/info" => {
                        r#"{"name":"a.txt","type":"file","modified":1794841200000,"size":4}"#
                            .to_string()
                    }
                    "/mounts/M/files/get" => {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        "else".to_string()
                    }
                    _ => String::new(),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.content_base_override = Some(format!("http://{addr}"));
        let rows = provider.list_versions("/a.txt").await.expect("history");
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.txt");
        std::fs::write(&out, "before").unwrap();
        let refused = provider
            .download_version("/a.txt", &rows[0].id, out.to_str().unwrap())
            .await;
        assert!(
            matches!(&refused, Err(ProviderError::TransferFailed(m)) if m.contains("no hash")),
            "{refused:?}"
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"before");
        assert_eq!(gets.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The bare `current` id reads the file as its bound row does: a 206
    /// fragment is refused and the destination stays as it was.
    #[tokio::test]
    async fn a_partial_answer_for_the_bare_current_row_is_not_saved() {
        let app =
            axum::Router::new().fallback(axum::routing::any(|uri: axum::http::Uri| async move {
                if uri.path() == "/mounts/M/files/get" {
                    (axum::http::StatusCode::PARTIAL_CONTENT, "li")
                } else {
                    (axum::http::StatusCode::NOT_FOUND, "")
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.content_base_override = Some(format!("http://{addr}"));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.txt");
        std::fs::write(&out, "before").unwrap();
        let partial = provider
            .download_version(
                "/a.txt",
                super::super::CURRENT_VERSION_ID,
                out.to_str().unwrap(),
            )
            .await;
        assert!(
            matches!(&partial, Err(ProviderError::TransferFailed(m)) if m.contains("206")),
            "{partial:?}"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "before");
    }

    /// Row 0 of the versions dialog, `current`, is the file itself: its
    /// download asks for no `version`, its restore sends no request at all,
    /// and a past version still downloads by its own id.
    #[tokio::test]
    async fn the_current_row_is_the_file_itself_and_a_past_one_its_version() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        // Every request is recorded whatever its method; a file is served
        // only for exactly `path=/a.txt`, with no `version` (the file) or
        // exactly `version=k1`.
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(format!("{method} {uri}"));
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    let values = |name: &str| -> Vec<String> {
                        url.query_pairs()
                            .filter(|(k, _)| k == name)
                            .map(|(_, v)| v.into_owned())
                            .collect()
                    };
                    let refused = (axum::http::StatusCode::NOT_FOUND, "");
                    if method != axum::http::Method::GET
                        || uri.path() != "/mounts/M/files/get"
                        || values("path") != ["/a.txt"]
                    {
                        return refused;
                    }
                    match values("version").as_slice() {
                        [] => (axum::http::StatusCode::OK, "live"),
                        [v] if v == "k1" => (axum::http::StatusCode::OK, "one"),
                        _ => refused,
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.content_base_override = Some(format!("http://{addr}"));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.txt");
        let out = out.to_str().unwrap();

        provider
            .download_version("/a.txt", super::super::CURRENT_VERSION_ID, out)
            .await
            .expect("the current row downloads the file");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "live");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("version=")),
            "{calls:?}"
        );

        let before = calls.lock().unwrap().len();
        let restored = provider
            .restore_version("/a.txt", super::super::CURRENT_VERSION_ID)
            .await;
        assert!(
            matches!(restored, Err(ProviderError::NotSupported(_))),
            "{restored:?}"
        );
        assert_eq!(calls.lock().unwrap().len(), before, "{calls:?}");

        provider
            .download_version("/a.txt", "k1", out)
            .await
            .expect("a past version downloads by its id");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "one");
    }

    /// A provider on a Koofr double that answers every request 409
    /// `AlreadyExists` and records its path.
    async fn provider_on_refusing_koofr(
    ) -> (KoofrProvider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            seen.lock().unwrap().push(uri.path().to_string());
            async {
                (
                    axum::http::StatusCode::CONFLICT,
                    r#"{"error":{"code":"AlreadyExists","message":"File already exists"}}"#,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, calls)
    }

    /// A rename onto its own path is a no-op everywhere else; Koofr refused
    /// it (live on 2026-09-26). Nothing is sent.
    /// A listing does not move the current folder: `cd` does. Koofr's
    /// listing moved it, and with a relative path joined to the current
    /// folder, a relative path listed twice (the CLI's sync doctor lists the
    /// root it was given, then walks it) reached `/docs/docs`.
    #[tokio::test]
    async fn a_listing_leaves_the_current_folder_where_it_is() {
        use std::sync::{Arc, Mutex};
        let listed: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&listed);
        let app = axum::Router::new().route(
            "/mounts/M/files/list",
            axum::routing::get(move |uri: axum::http::Uri| {
                let seen = Arc::clone(&seen);
                async move {
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    let path = url
                        .query_pairs()
                        .find(|(k, _)| k == "path")
                        .map(|(_, v)| v.to_string())
                        .unwrap_or_default();
                    seen.lock().unwrap().push(path);
                    axum::Json(serde_json::json!({ "files": [] }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));

        provider.list("docs").await.expect("first listing");
        provider.list("docs").await.expect("second listing");
        assert_eq!(*listed.lock().unwrap(), ["/docs", "/docs"]);
        assert_eq!(provider.pwd().await.unwrap(), "/");
    }

    #[tokio::test]
    async fn a_rename_onto_its_own_path_sends_nothing() {
        let (mut provider, calls) = provider_on_refusing_koofr().await;
        provider.rename("/a.txt", "/a.txt").await.expect("no-op");
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A Koofr double that keeps `items` (path, content, is a folder) in
    /// memory: `info` finds them, `rename` and `move` move one (409
    /// `AlreadyExists` onto a taken path), `remove` deletes one. Returns a
    /// provider on it, the items, and every change as `rename FROM TO` or
    /// `remove PATH`.
    #[allow(clippy::type_complexity)]
    async fn provider_on_koofr_items(
        items: &[(&str, &str, bool)],
    ) -> (
        KoofrProvider,
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, (String, bool)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let store: Arc<Mutex<std::collections::BTreeMap<String, (String, bool)>>> =
            Arc::new(Mutex::new(
                items
                    .iter()
                    .map(|(path, content, dir)| (path.to_string(), (content.to_string(), *dir)))
                    .collect(),
            ));
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let (items, seen) = (Arc::clone(&store), Arc::clone(&changes));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri, body: String| {
                let (items, seen) = (Arc::clone(&items), Arc::clone(&seen));
                async move {
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    let path = url
                        .query_pairs()
                        .find(|(k, _)| k == "path")
                        .map(|(_, v)| v.to_string())
                        .unwrap_or_default();
                    let args: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let refused = |status: u16, code: &str| {
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            format!(r#"{{"error":{{"code":"{code}","message":"{code}"}}}}"#),
                        )
                            .into_response()
                    };
                    let mut items = items.lock().unwrap();
                    let parent = |p: &str| p.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap();
                    let target = match uri.path() {
                        "/mounts/M/files/info" => {
                            return match items.get(&path) {
                                Some((_, dir)) => axum::Json(serde_json::json!({
                                    "name": path.rsplit('/').next().unwrap(),
                                    "type": if *dir { "dir" } else { "file" },
                                }))
                                .into_response(),
                                None => refused(404, "NotFound"),
                            };
                        }
                        "/mounts/M/files/remove" => {
                            items.remove(&path);
                            seen.lock().unwrap().push(format!("remove {path}"));
                            return axum::Json(serde_json::json!({})).into_response();
                        }
                        "/mounts/M/files/rename" => {
                            format!("{}/{}", parent(&path), args["name"].as_str().unwrap_or(""))
                        }
                        "/mounts/M/files/move" => args["toPath"].as_str().unwrap_or("").to_string(),
                        other => return refused(400, other),
                    };
                    if items.contains_key(&target) {
                        return refused(409, "AlreadyExists");
                    }
                    let Some(item) = items.remove(&path) else {
                        return refused(404, "NotFound");
                    };
                    items.insert(target.clone(), item);
                    seen.lock().unwrap().push(format!("rename {path} {target}"));
                    axum::Json(serde_json::json!({})).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, store, changes)
    }

    /// Koofr's rename and move never overwrite, so the replace behind CLI
    /// `edit` and the served WebDAV MOVE with `Overwrite: T` was the rename,
    /// which Koofr refuses onto the file it is meant to replace (409, live on
    /// 2026-09-26). It now sets the old file aside, renames the new one in
    /// and removes the one set aside.
    #[tokio::test]
    async fn a_replace_sets_the_old_file_aside_renames_the_new_one_in_then_removes_it() {
        let (mut provider, store, changes) =
            provider_on_koofr_items(&[("/d/a.txt", "A", false), ("/d/b.txt", "B", false)]).await;
        provider
            .replace("/d/a.txt", "/d/b.txt")
            .await
            .expect("replace");
        let changes = changes.lock().unwrap().clone();
        assert_eq!(changes.len(), 3, "{changes:?}");
        assert!(
            changes[0].starts_with("rename /d/b.txt /d/.aeroftp-replaced-")
                && changes[0].ends_with(".b.txt"),
            "{changes:?}"
        );
        assert_eq!(changes[1], "rename /d/a.txt /d/b.txt");
        assert!(
            changes[2].starts_with("remove /d/.aeroftp-replaced-")
                && changes[2].ends_with(".b.txt"),
            "{changes:?}"
        );
        let store = store.lock().unwrap().clone();
        assert_eq!(store.len(), 1, "{store:?}");
        assert_eq!(store["/d/b.txt"].0, "A");
    }

    /// The replace sets the old item aside, so the name is empty for a
    /// moment: no atomic replace is claimed, and the callers that need one
    /// refuse before they write.
    #[tokio::test]
    async fn koofr_does_not_claim_an_atomic_replace() {
        let (mut provider, _) = provider_on_refusing_koofr().await;
        assert!(!provider.supports_atomic_replace().await.unwrap());
        assert!(provider.replace_sets_aside());
    }

    // Row 4 (#347): the body-level Koofr error code drives the variant; a code we
    // do not special-case folds into ServerError with the HTTP status in the message.
    #[test]
    fn classify_koofr_error_maps_body_codes_to_variants() {
        let nf = r#"{"error":{"code":"NotFound","message":"file not found"}}"#;
        assert!(matches!(
            KoofrProvider::classify_koofr_error(404, nf),
            ProviderError::NotFound(ref m) if m.starts_with("Koofr: not found")
        ));

        let forbidden = r#"{"error":{"code":"Forbidden","message":"no access"}}"#;
        assert!(matches!(
            KoofrProvider::classify_koofr_error(403, forbidden),
            ProviderError::PermissionDenied(ref m) if m.starts_with("Koofr: access refused")
        ));

        let unauth = r#"{"error":{"code":"Unauthorized","message":"bad app password"}}"#;
        assert!(matches!(
            KoofrProvider::classify_koofr_error(401, unauth),
            ProviderError::AuthenticationFailed(ref m) if m.starts_with("Koofr: the app password")
        ));

        // Unknown body code -> ServerError carrying the status (Display form),
        // with the code and the message by their length only.
        let other = r#"{"error":{"code":"Teapot","message":"short and stout"}}"#;
        match KoofrProvider::classify_koofr_error(409, other) {
            ProviderError::ServerError(msg) => {
                assert!(msg.contains("409 Conflict"), "got: {msg}");
                assert!(msg.contains("a code of 6 bytes"), "got: {msg}");
                assert!(!msg.contains("Teapot"), "got: {msg}");
                assert!(!msg.contains("short and stout"), "got: {msg}");
            }
            e => panic!("expected ServerError, got {e:?}"),
        }
    }

    // A missing code or message is said to be missing.
    #[test]
    fn classify_koofr_error_defaults_missing_code_and_message() {
        let only_error = r#"{"error":{}}"#;
        match KoofrProvider::classify_koofr_error(500, only_error) {
            ProviderError::ServerError(msg) => {
                assert!(msg.contains("500 Internal Server Error"), "got: {msg}");
                assert!(msg.contains("no code"), "got: {msg}");
                assert!(msg.contains("no message"), "got: {msg}");
            }
            e => panic!("expected ServerError, got {e:?}"),
        }
    }

    // A body that is not the Koofr error envelope (or has no `error` field) falls
    // through to the sanitized-body ServerError branch, still tagged with the status.
    #[test]
    fn classify_koofr_error_falls_back_to_sanitized_body() {
        // Valid JSON but no `error` key.
        match KoofrProvider::classify_koofr_error(502, r#"{"unexpected":"shape"}"#) {
            ProviderError::ServerError(msg) => {
                assert!(msg.contains("502 Bad Gateway"), "got: {msg}");
            }
            e => panic!("expected ServerError, got {e:?}"),
        }
        // Non-JSON garbage body: still a ServerError, never a panic.
        match KoofrProvider::classify_koofr_error(503, "<html>maintenance</html>") {
            ProviderError::ServerError(msg) => {
                assert!(msg.contains("503 Service Unavailable"), "got: {msg}");
            }
            e => panic!("expected ServerError, got {e:?}"),
        }
    }

    /// Koofr's structured refusal keeps its status and the variant of a
    /// known code, and shows none of its server text: an opaque app
    /// password echoed in the message, in the code or in a bare body has no
    /// pattern a scrub would see.
    #[test]
    fn a_structured_koofr_refusal_keeps_its_code_and_scrubs_its_message() {
        const ECHO: &str = "Opaque9AppPassword7";
        let body =
            |code: &str| format!(r#"{{"error":{{"code":"{code}","message":"refused {ECHO}"}}}}"#);
        let shown = |error: ProviderError| error.to_string();
        let refused = KoofrProvider::classify_koofr_error(403, &body("Forbidden"));
        assert!(
            matches!(refused, ProviderError::PermissionDenied(_)),
            "{refused:?}"
        );
        for (status, error) in [
            (403, refused),
            (
                507,
                KoofrProvider::classify_koofr_error(507, &body("QuotaExceeded")),
            ),
            (500, KoofrProvider::classify_koofr_error(500, &body(ECHO))),
            (
                502,
                KoofrProvider::classify_koofr_error(502, &format!("bad {ECHO}")),
            ),
        ] {
            let msg = shown(error);
            assert!(msg.contains("not shown"), "{status}: {msg}");
            assert!(!msg.contains(ECHO), "{status}: {msg}");
        }
    }

    /// A version read needs a final 2xx: a 303 the client did not follow
    /// (no Location) carries no version listing, where before it was read
    /// as one.
    #[tokio::test]
    async fn a_version_read_answered_by_a_redirect_is_refused() {
        let answer = |status: u16| {
            reqwest::Response::from(
                http::Response::builder()
                    .status(status)
                    .body(r#"{"versions":[]}"#.to_string())
                    .unwrap(),
            )
        };
        let redirected = KoofrProvider::check_version_response(answer(303)).await;
        assert!(
            matches!(&redirected, Err(ProviderError::ServerError(m)) if m.contains("redirect")),
            "{redirected:?}"
        );
        assert!(KoofrProvider::check_version_response(answer(200))
            .await
            .is_ok());
    }

    #[test]
    fn test_format_timestamp() {
        assert_eq!(KoofrProvider::format_timestamp(0), None);
        assert_eq!(KoofrProvider::format_timestamp(-1), None);
        // 2024-03-01 00:00:00 UTC = 1709251200000 ms
        let ts = KoofrProvider::format_timestamp(1709251200000);
        assert!(ts.is_some());
        assert!(ts.unwrap().starts_with("2024-03-01"));
    }

    #[test]
    fn test_config_validation() {
        let config = ProviderConfig {
            name: "test".into(),
            provider_type: ProviderType::Koofr,
            host: "app.koofr.net".into(),
            port: Some(443),
            username: Some("test@example.com".into()),
            password: Some("app-password".into()),
            initial_path: None,
            extra: HashMap::new(),
        };
        let result = KoofrConfig::from_provider_config(&config);
        assert!(result.is_ok());

        // Missing email
        let config_no_email = ProviderConfig {
            username: None,
            ..config.clone()
        };
        assert!(KoofrConfig::from_provider_config(&config_no_email).is_err());

        // Empty password
        let config_no_pass = ProviderConfig {
            password: Some(String::new()),
            ..config.clone()
        };
        assert!(KoofrConfig::from_provider_config(&config_no_pass).is_err());
    }

    // Fields observed on a real POST and GET. IDs, paths and URLs are synthetic.
    fn sample_link() -> serde_json::Value {
        serde_json::json!({
            "id":"L1", "path":"/a.txt", "hasPassword":false,
            "url":"https://example.test/long", "shortUrl":"https://example.test/s",
            "created":1798663751566_i64, "validTo":1799873351557_i64
        })
    }

    async fn link_fixture(
        links: serde_json::Value,
    ) -> (KoofrProvider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let deletes: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = deletes.clone();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let path = uri.path();
                let reply = match method {
                    axum::http::Method::POST if path == "/mounts/M/links" => {
                        (201, links[0].to_string())
                    }
                    axum::http::Method::GET if path == "/mounts/M/links" => {
                        (200, serde_json::json!({"links":links}).to_string())
                    }
                    axum::http::Method::DELETE => {
                        seen.lock().unwrap().push(path.to_string());
                        (204, String::new())
                    }
                    _ => (404, String::new()),
                };
                async move { (axum::http::StatusCode::from_u16(reply.0).unwrap(), reply.1) }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = identity_test_provider();
        p.connected = true;
        p.mount_id = "M".into();
        p.api_base_override = Some(format!("http://{addr}"));
        (p, deletes)
    }

    #[tokio::test]
    async fn koofr_link_created_with_numeric_deadline() {
        let (mut p, _) = link_fixture(serde_json::json!([sample_link()])).await;
        let link = p
            .create_share_link("/a.txt", Default::default())
            .await
            .unwrap();
        assert_eq!(link.url, "https://example.test/s");
        assert_eq!(link.expires_at.as_deref(), Some("2027-01-13T20:49:11.557Z"));
    }

    #[tokio::test]
    async fn koofr_link_dates_distinguish_creation_from_validity() {
        let (mut p, _) = link_fixture(serde_json::json!([
            sample_link(),
            {"id":"L2","path":"/a.txt","url":"short","validFrom":1798663751566_i64,"validTo":0},
            {"id":"L3","path":"/a.txt","url":"short","created":null,"validTo":null},
            {"id":"L4","path":"/a.txt","url":"short","hasPassword":true},
            {"id":"L5","path":"/a.txt","url":"long","shortUrl":"","validTo":"2027-01-01T00:00:00Z"}
        ]))
        .await;
        let rows = p.list_share_links("/a.txt").await.unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows[0].created_at.as_deref(),
            Some("2026-12-30T20:49:11.566Z")
        );
        assert_eq!(
            rows[0].expires_at.as_deref(),
            Some("2027-01-13T20:49:11.557Z")
        );
        assert!(rows[1..4]
            .iter()
            .all(|l| l.created_at.is_none() && l.expires_at.is_none()));
        assert!(rows[3].password_protected);
        assert_eq!(rows[4].url, "long");
        assert_eq!(rows[4].expires_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    }

    #[tokio::test]
    async fn koofr_link_revoke_opaque_url_by_exact_path() {
        let (mut p, deletes) = link_fixture(serde_json::json!([
            {"id":"right","path":"/a.txt","url":"https://example.test/s"}
        ]))
        .await;
        p.remove_share_link("/a.txt").await.unwrap();
        assert_eq!(*deletes.lock().unwrap(), ["/mounts/M/links/right"]);
    }

    #[tokio::test]
    async fn koofr_link_no_url_guess_or_similar_name() {
        let (mut p, deletes) = link_fixture(serde_json::json!([
            {"id":"backup","path":"/a.txt.bak","url":"https://example.test/a.txt.bak"},
            {"id":"unknown","url":"https://example.test/a.txt"},
            {"id":"first","path":"/a.txt","url":"short"},
            {"id":"second","path":"/a.txt","url":"short2"}
        ]))
        .await;
        let rows = p.list_share_links("/a.txt").await.unwrap();
        assert_eq!(
            rows.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        p.remove_share_link("/a.txt").await.unwrap();
        assert_eq!(
            *deletes.lock().unwrap(),
            ["/mounts/M/links/first", "/mounts/M/links/second"]
        );
    }

    #[tokio::test]
    async fn koofr_link_missing_or_invalid_target_never_succeeds() {
        let (mut p, deletes) = link_fixture(serde_json::json!([
            {"id":"../files","path":"/a.txt","url":"short"}
        ]))
        .await;
        assert!(p.remove_share_link("/missing").await.is_err());
        assert!(p.remove_share_link("/a.txt").await.is_err());
        assert!(deletes.lock().unwrap().is_empty());
    }

    /// Revoking one link out of the Manage list deletes that link by its
    /// id. Through the path alone the backend looked for the path inside the
    /// link URL, which a short link does not contain.
    #[tokio::test]
    async fn revoking_a_listed_link_deletes_that_link_id() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                seen.lock().unwrap().push(format!(
                    "{method} {}{}",
                    uri.path(),
                    uri.query().map(|q| format!("?{q}")).unwrap_or_default()
                ));
                async { (axum::http::StatusCode::OK, r#"{}"#) }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = KoofrProvider::new(KoofrConfig {
            email: "u@example.com".to_string(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.mount_id = "M".to_string();
        provider.api_base_override = Some(format!("http://{addr}"));

        provider
            .remove_share_link_by_id("/a.txt", "L-1_a")
            .await
            .expect("deleted");
        let refused = provider.remove_share_link_by_id("/a.txt", "../files").await;
        assert!(
            matches!(refused, Err(ProviderError::InvalidPath(_))),
            "{refused:?}"
        );
        assert_eq!(*calls.lock().unwrap(), ["DELETE /mounts/M/links/L-1_a"]);
    }
}
