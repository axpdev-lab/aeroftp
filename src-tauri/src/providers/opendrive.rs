//! OpenDrive Cloud Storage Provider
//!
//! Native REST API integration using session-based authentication.
//! API reference: docs/dev/guides/opendrive/OPENDRIVE-API.md

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use flate2::{write::ZlibEncoder, Compression};
use futures_util::future::BoxFuture;
use md5::{Digest, Md5};
use reqwest::multipart;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};
use url::form_urlencoded;

use super::{
    response_bytes_with_limit, sanitize_api_error, MultipartHandle, ProviderConfig, ProviderError,
    ProviderType, RemoteEntry, ShareLinkCapabilities, ShareLinkOptions, ShareLinkResult,
    StorageInfo, StorageProvider, UploadedPart, MAX_DOWNLOAD_TO_BYTES,
};

/// OpenDrive chunked-upload size threshold (S3-T04).
///
/// Below this size the runner keeps the legacy single-shot path that
/// gzips the whole file and POSTs it through `upload_file_chunk2` with
/// `chunk_offset=0`. At or above, it switches to the multipart trait
/// path which dispatches independent chunks with the same temp_location.
const OPENDRIVE_MULTIPART_THRESHOLD: u64 = 5 * 1024 * 1024;

/// OpenDrive chunked-upload preferred part size (S3-T04).
///
/// OpenDrive accepts arbitrary chunk sizes against `temp_location` but
/// recommends 5-10 MiB. 5 MiB matches the threshold so a 6 MiB file
/// produces two chunks rather than one tail-heavy chunk.
const OPENDRIVE_MULTIPART_PART_SIZE: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct OpenDriveConfig {
    pub host: String,
    pub username: String,
    pub password: SecretString,
    pub initial_path: Option<String>,
    /// #252: per-account default privacy applied to newly created folders
    /// (`mkdir`) and freshly uploaded files. `None` preserves the legacy
    /// behaviour (folders created Private, files left as OpenDrive assigns).
    pub default_privacy: Option<OpenDriveAccessLevel>,
}

impl OpenDriveConfig {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let username = config
            .username
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("Username is required".into()))?;
        let password = config
            .password
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("Password is required".into()))?;

        Ok(Self {
            host: normalize_opendrive_api_host(&config.host),
            username,
            password: password.into(),
            initial_path: config.initial_path.clone(),
            default_privacy: config
                .extra
                .get("default_privacy")
                .and_then(|v| OpenDriveAccessLevel::from_token(v)),
        })
    }
}

/// OpenDrive's REST API lives on `dev.opendrive.com`; its WebDAV frontend on
/// `webdav.opendrive.com`. A profile switched from the WebDAV preset into the
/// native API mode without a preset could keep the WebDAV host, so the API call
/// would hit the WebDAV HTML auth page instead of the JSON API (#368). Normalize
/// an empty, WebDAV-frontend, or bare-domain host to the API host; auto-correct
/// with a warning so already-saved bad profiles self-heal across CLI/MCP/GUI.
/// Any other host (a deliberate custom endpoint) is passed through untouched.
/// `OpenDriveProvider::new` adds the scheme and the `/api/v1` suffix, so a bare
/// hostname is the expected return shape.
fn normalize_opendrive_api_host(host: &str) -> String {
    let trimmed = host.trim();
    let bare = trimmed
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if bare.is_empty() || bare.contains("webdav.opendrive.com") || bare == "opendrive.com" {
        if !bare.is_empty() {
            tracing::warn!(
                "[OpenDrive] API host '{}' points at the WebDAV frontend or a bare domain; \
                 using dev.opendrive.com (AeroFTP appends /api/v1)",
                trimmed
            );
        }
        return "dev.opendrive.com".to_string();
    }
    trimmed.to_string()
}

fn deserialize_optional_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(string) => string.trim().parse().ok(),
        _ => None,
    }))
}

#[derive(Debug, Deserialize)]
struct LoginResponse {
    #[serde(rename = "SessionID")]
    session_id: Option<String>,
    #[serde(
        rename = "UserID",
        default,
        deserialize_with = "deserialize_optional_u64"
    )]
    user_id: Option<u64>,
    #[serde(rename = "UserName")]
    user_name: Option<String>,
    #[serde(rename = "UserPlan")]
    user_plan: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SessionInfoResponse {
    #[serde(rename = "SessionID")]
    _session_id: Option<String>,
    #[serde(rename = "UserName")]
    user_name: Option<String>,
    #[serde(rename = "UserPlan")]
    user_plan: Option<String>,
    #[serde(rename = "DriveName")]
    drive_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserInfoResponse {
    #[serde(
        rename = "UserID",
        default,
        deserialize_with = "deserialize_optional_u64"
    )]
    user_id: Option<u64>,
    #[serde(rename = "UserName")]
    user_name: Option<String>,
    #[serde(rename = "UserPlan")]
    user_plan: Option<String>,
    #[serde(rename = "MaxStorage")]
    max_storage: Option<serde_json::Value>,
    #[serde(rename = "StorageUsed")]
    storage_used: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ExpiringFileLinkResponse {
    #[serde(rename = "DownloadLink")]
    download_link: Option<String>,
    #[serde(rename = "StreamingLink")]
    streaming_link: Option<String>,
    #[serde(rename = "Link")]
    link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExpiringFolderLinkResponse {
    #[serde(rename = "Link")]
    link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TrashListResponse {
    #[serde(rename = "Folders", default)]
    folders: Vec<OpenDriveTrashFolder>,
    #[serde(rename = "Files", default)]
    files: Vec<OpenDriveTrashFile>,
}

#[derive(Debug, Deserialize)]
struct OpenDriveTrashFolder {
    #[serde(rename = "FolderID", alias = "FolderId")]
    folder_id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "DateTrashed")]
    date_trashed: Option<serde_json::Value>,
    #[serde(rename = "DateModified")]
    date_modified: Option<serde_json::Value>,
    #[serde(rename = "Access")]
    access: Option<serde_json::Value>,
    #[serde(rename = "Link")]
    link: Option<String>,
    #[serde(rename = "Encrypted")]
    encrypted: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OpenDriveTrashFile {
    #[serde(rename = "FileId", alias = "FileID")]
    file_id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "GroupID")]
    _group_id: Option<serde_json::Value>,
    #[serde(rename = "Extension")]
    extension: Option<String>,
    #[serde(rename = "Size")]
    size: Option<serde_json::Value>,
    #[serde(rename = "DateTrashed")]
    date_trashed: Option<serde_json::Value>,
    #[serde(rename = "DateModified")]
    date_modified: Option<serde_json::Value>,
    #[serde(rename = "Access")]
    access: Option<serde_json::Value>,
    #[serde(rename = "Link")]
    link: Option<String>,
    #[serde(rename = "ThumbLink")]
    thumb_link: Option<String>,
    #[serde(rename = "Encrypted")]
    encrypted: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct FolderIdByPathResponse {
    #[serde(rename = "FolderId")]
    folder_id: Option<String>,
    #[serde(rename = "FolderID")]
    folder_id_alt: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileIdByPathResponse {
    #[serde(rename = "FileId")]
    file_id: Option<String>,
    #[serde(rename = "DownloadLink")]
    _download_link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FolderListResponse {
    #[serde(rename = "DirUpdateTime")]
    _dir_update_time: Option<serde_json::Value>,
    #[serde(rename = "Folders", default)]
    folders: Vec<OpenDriveFolder>,
    #[serde(rename = "Files", default)]
    files: Vec<OpenDriveFile>,
}

#[derive(Debug, Deserialize)]
struct OpenDriveFolder {
    #[serde(rename = "FolderID", alias = "FolderId")]
    folder_id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "DateModified")]
    date_modified: Option<serde_json::Value>,
    #[serde(rename = "Access")]
    access: Option<serde_json::Value>,
    #[serde(rename = "Link")]
    link: Option<String>,
    #[serde(rename = "Encrypted")]
    encrypted: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenDriveFile {
    #[serde(rename = "FileId", alias = "FileID")]
    file_id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "Size")]
    size: Option<serde_json::Value>,
    #[serde(rename = "DateModified")]
    date_modified: Option<serde_json::Value>,
    #[serde(rename = "Access")]
    access: Option<serde_json::Value>,
    #[serde(rename = "Extension")]
    extension: Option<String>,
    #[serde(rename = "DownloadLink")]
    download_link: Option<String>,
    #[serde(rename = "StreamingLink")]
    streaming_link: Option<String>,
    #[serde(rename = "ThumbLink")]
    thumb_link: Option<String>,
    #[serde(rename = "FileHash")]
    file_hash: Option<String>,
    #[serde(rename = "Link")]
    link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FolderInfoResponse {
    #[serde(rename = "FolderID", alias = "FolderId")]
    folder_id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "DateModified")]
    date_modified: Option<serde_json::Value>,
    #[serde(rename = "Access")]
    access: Option<serde_json::Value>,
    #[serde(rename = "Link")]
    link: Option<String>,
    #[serde(rename = "Encrypted")]
    encrypted: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileInfoResponse {
    #[serde(rename = "FileId", alias = "FileID")]
    file_id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "Extension")]
    extension: Option<String>,
    #[serde(rename = "Size")]
    size: Option<serde_json::Value>,
    #[serde(rename = "DateModified")]
    date_modified: Option<serde_json::Value>,
    #[serde(rename = "Access")]
    access: Option<serde_json::Value>,
    #[serde(rename = "DownloadLink")]
    download_link: Option<String>,
    #[serde(rename = "StreamingLink")]
    streaming_link: Option<String>,
    #[serde(rename = "ThumbLink")]
    thumb_link: Option<String>,
    #[serde(rename = "FileHash")]
    file_hash: Option<String>,
    #[serde(rename = "Link")]
    link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CreateFolderResponse {
    #[serde(rename = "FolderID", alias = "FolderId")]
    _folder_id: Option<String>,
}

/// Side-band metadata embedded in `MultipartHandle.upload_id` for the
/// OpenDrive chunked-session path (S3-T04). Carries the server-issued
/// `file_id` and `temp_location` alongside the resolved `file_hash`,
/// `file_name`, and total/part-size pair so `upload_part` and
/// `complete_multipart_upload` can rebuild every form post without a
/// second resolve round-trip.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct OpenDriveMultipartMeta {
    file_id: String,
    temp_location: String,
    file_hash: String,
    name: String,
    total: u64,
    part: u64,
}

impl OpenDriveMultipartMeta {
    fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    fn decode(raw: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(raw).map_err(|e| {
            ProviderError::Other(format!("OpenDrive multipart handle decode failed: {}", e))
        })
    }
}

/// Compute the per-chunk size the runner should slice `total` bytes into.
///
/// Caps at `OPENDRIVE_MULTIPART_PART_SIZE` and never returns zero.
fn opendrive_runner_part_size(total: u64) -> u64 {
    OPENDRIVE_MULTIPART_PART_SIZE.min(total.max(1))
}

#[derive(Debug, Deserialize)]
struct CreateFileResponse {
    #[serde(rename = "FileId", alias = "FileID")]
    file_id: Option<String>,
    #[serde(rename = "TempLocation")]
    temp_location: Option<String>,
    #[serde(rename = "RequireCompression")]
    require_compression: Option<serde_json::Value>,
    #[serde(rename = "RequireHashOnly")]
    _require_hash_only: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OpenUploadResponse {
    #[serde(rename = "TempLocation")]
    temp_location: Option<String>,
    #[serde(rename = "RequireCompression")]
    require_compression: Option<serde_json::Value>,
    #[serde(rename = "RequireHashOnly")]
    _require_hash_only: Option<serde_json::Value>,
}

fn parse_u64_value(value: Option<&serde_json::Value>) -> u64 {
    match value {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.parse::<u64>().unwrap_or(0),
        Some(serde_json::Value::Bool(b)) => u64::from(*b),
        _ => 0,
    }
}

fn parse_boolish(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(serde_json::Value::String(s)) => {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }
        _ => false,
    }
}

/// Maps the raw OpenDrive `Access` numeric value into an AeroFTP-canonical
/// privacy token surfaced via `RemoteEntry.permissions`.
///
/// Mapping confirmed against the OpenDrive API samples (see
/// `docs/dev/guides/opendrive/manual/api-samples/api-samples/test_set_folder_access.php`
/// and `test_set_file_access.php`):
/// - `0` -> `private` (owner only)
/// - `1` -> `public` (anyone with the link can access; searchable)
/// - `2` -> `hidden` (accessible by direct link only; not searchable)
///
/// The raw integer is still preserved under `metadata["opendrive_access"]`
/// for callers that need the original value.
fn access_to_permissions(access: u64) -> Option<&'static str> {
    match access {
        0 => Some("private"),
        1 => Some("public"),
        2 => Some("hidden"),
        _ => None,
    }
}

/// Typed OpenDrive access level for `file/access.json` and
/// `folder/setaccess.json`.
///
/// Same numeric mapping as [`access_to_permissions`] (0=private,
/// 1=public, 2=hidden); kept as a dedicated enum so callers don't
/// have to reason about the magic integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenDriveAccessLevel {
    Private,
    Public,
    Hidden,
}

impl OpenDriveAccessLevel {
    fn to_api_value(self) -> &'static str {
        match self {
            OpenDriveAccessLevel::Private => "0",
            OpenDriveAccessLevel::Public => "1",
            OpenDriveAccessLevel::Hidden => "2",
        }
    }

    /// Parse the canonical lowercase token (`private`/`public`/`hidden`) used
    /// by the Tauri commands and the persisted `default_privacy` option.
    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "private" => Some(OpenDriveAccessLevel::Private),
            "public" => Some(OpenDriveAccessLevel::Public),
            "hidden" => Some(OpenDriveAccessLevel::Hidden),
            _ => None,
        }
    }
}

fn parse_timestamp_to_iso(value: Option<&serde_json::Value>) -> Option<String> {
    let raw = match value {
        Some(serde_json::Value::Number(n)) => n.as_i64(),
        Some(serde_json::Value::String(s)) => s.parse::<i64>().ok(),
        _ => None,
    }?;
    if raw <= 0 {
        return None;
    }

    let seconds = if raw > 9_999_999_999 { raw / 1000 } else { raw };
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0).map(|dt| dt.to_rfc3339())
}

fn normalize_path(path: &str) -> Result<String, ProviderError> {
    if path.contains('\0') {
        return Err(ProviderError::InvalidPath("Path contains null byte".into()));
    }

    // `\` is still read as a separator (a typed Windows-style path), but a
    // `.` or `..` that only a backslash split out is refused: a name such as
    // `a\..\..\secret.txt` would otherwise climb out of its folder and an
    // action on it reach a different file (deep-scan 67).
    let mut segments = Vec::new();
    for slash_segment in path.split('/') {
        let from_backslash = slash_segment.contains('\\');
        for segment in slash_segment.split('\\') {
            match segment {
                "." | ".." if from_backslash => {
                    return Err(ProviderError::InvalidPath(format!(
                        "OpenDrive path has a `{segment}` between backslashes, which cannot be addressed safely: {path}"
                    )));
                }
                "" | "." => {}
                ".." => {
                    let _ = segments.pop();
                }
                value => segments.push(value),
            }
        }
    }

    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

fn split_parent_child(path: &str) -> (String, String) {
    let normalized = if path.is_empty() { "/" } else { path };
    if normalized == "/" {
        return ("/".to_string(), String::new());
    }

    match normalized.rsplit_once('/') {
        Some(("", child)) => ("/".to_string(), child.to_string()),
        Some((parent, child)) => (parent.to_string(), child.to_string()),
        None => ("/".to_string(), normalized.to_string()),
    }
}

pub struct OpenDriveProvider {
    config: OpenDriveConfig,
    client: reqwest::Client,
    api_base: String,
    connected: bool,
    session_id: String,
    current_path: String,
    account_name: Option<String>,
    account_id: Option<u64>,
    user_plan: Option<String>,
    /// Tracks last successful API call for proactive session refresh
    last_activity: std::time::Instant,
}

impl OpenDriveProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: OpenDriveConfig) -> Self {
        let host = if config.host.starts_with("http://") || config.host.starts_with("https://") {
            config.host.trim_end_matches('/').to_string()
        } else {
            format!("https://{}", config.host.trim_end_matches('/'))
        };

        let client = reqwest::Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .connect_timeout(crate::providers::http_limits::limit(
                std::time::Duration::from_secs(30),
            ))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            config,
            client,
            api_base: format!("{}/api/v1", host),
            connected: false,
            session_id: String::new(),
            current_path: "/".to_string(),
            account_name: None,
            account_id: None,
            user_plan: None,
            last_activity: std::time::Instant::now(),
        }
    }

    /// Re-authenticate if the session has likely expired (~50 min threshold).
    /// Called before API operations to avoid mid-transfer failures.
    async fn ensure_session(&mut self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        // OpenDrive sessions expire after ~60 min. Refresh proactively at 50 min.
        if self.last_activity.elapsed() > std::time::Duration::from_secs(50 * 60) {
            tracing::info!(
                "[OpenDrive] Session likely expired ({}s idle), re-authenticating",
                self.last_activity.elapsed().as_secs()
            );
            self.reauth().await?;
        }
        Ok(())
    }

    /// Execute an API operation with automatic session handling:
    /// 1. Proactive refresh if idle > 50 min (covers the known ~60 min expiry window).
    /// 2. Reactive retry-once if the server returns 401 AuthenticationFailed
    ///    (covers early revocation, server-side invalidation, clock skew).
    ///
    /// The closure receives `&Self` and must return a `BoxFuture`. It may be invoked
    /// up to twice, so any captured state must be cheap to reconstruct. Callers read
    /// `self.session_id` inside the closure so the retry picks up the fresh session.
    async fn with_reauth<T, F>(&mut self, mut op: F) -> Result<T, ProviderError>
    where
        F: for<'a> FnMut(&'a Self) -> BoxFuture<'a, Result<T, ProviderError>>,
    {
        self.ensure_session().await?;
        match op(self).await {
            Err(ProviderError::AuthenticationFailed(msg)) => {
                tracing::warn!(
                    "[OpenDrive] 401 during API call, re-authenticating and retrying (msg: {msg})"
                );
                self.reauth().await?;
                op(self).await
            }
            other => other,
        }
    }

    /// Re-authenticate: login again to get a fresh session_id, preserving current_path.
    async fn reauth(&mut self) -> Result<(), ProviderError> {
        let response: LoginResponse = self
            .post_form(
                "session/login.json",
                &[
                    ("username", self.config.username.clone()),
                    ("passwd", self.config.password.expose_secret().to_string()),
                    ("version", "2.9.7".to_string()),
                    ("partner_id", String::new()),
                ],
            )
            .await?;

        self.session_id = response.session_id.ok_or_else(|| {
            ProviderError::AuthenticationFailed("Missing SessionID on reauth".into())
        })?;
        self.account_name = response.user_name.or(self.account_name.take());
        self.account_id = response.user_id.or(self.account_id);
        self.user_plan = response.user_plan.or(self.user_plan.take());
        self.last_activity = std::time::Instant::now();
        tracing::info!("[OpenDrive] Session refreshed successfully");
        Ok(())
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{}", self.api_base, path.trim_start_matches('/'))
    }

    /// Redact the live `session_id` from an arbitrary string before it reaches
    /// an error message or log. OpenDrive carries the session both as a query
    /// value (`?session_id=...`) and as a raw URL path segment (e.g.
    /// `file/info.json/{session_id}`), and reqwest's error `Display` echoes the
    /// full request URL on transport failures, so an unfiltered `e.to_string()`
    /// would leak the session token. Redacting by the literal value covers both
    /// encodings at once. Guard the empty case: `str::replace("", ...)` would
    /// otherwise splice the placeholder between every character.
    fn redact_session(&self, s: &str) -> String {
        if self.session_id.is_empty() {
            return s.to_string();
        }
        s.replace(&self.session_id, "***")
    }

    fn resolve_path(&self, path: &str) -> Result<String, ProviderError> {
        if path.is_empty() || path == "." {
            return Ok(self.current_path.clone());
        }
        // `normalize_path` takes `\` for a separator: a leading one is the root too.
        if path.starts_with(['/', '\\']) {
            normalize_path(path)
        } else {
            normalize_path(&format!(
                "{}/{}",
                self.current_path.trim_end_matches('/'),
                path
            ))
        }
    }

    async fn parse_error(&self, resp: reqwest::Response) -> ProviderError {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let message = sanitize_api_error(&body);
        if Self::body_refuses_a_taken_name(status.as_u16(), &body) {
            return ProviderError::AlreadyExists(message);
        }
        match status.as_u16() {
            400 => ProviderError::InvalidPath(message),
            401 => ProviderError::AuthenticationFailed(message),
            403 => {
                if Self::message_is_file_size_limit(&message) {
                    ProviderError::FileTooLarge(message)
                } else {
                    ProviderError::PermissionDenied(message)
                }
            }
            404 => ProviderError::NotFound(message),
            409 => ProviderError::AlreadyExists(message),
            500..=599 => ProviderError::ServerError(message),
            // `Other` displays its text bare, so the status goes first: the
            // answer of the server never opens the message a caller reads.
            other => ProviderError::Other(format!("HTTP {other}: {message}")),
        }
    }

    /// Whether an error answer is OpenDrive refusing a name that is taken:
    /// a 409, a JSON error whose `code` is 409, or a client error that says
    /// the item already exists. Without this a move refused in the window
    /// after the destination check reached the caller as InvalidPath, and
    /// sync and `mkdir -p` could not tell it from a bad path.
    fn body_refuses_a_taken_name(status: u16, body: &str) -> bool {
        if status == 409 {
            return true;
        }
        let code = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/error/code")
                    .and_then(serde_json::Value::as_u64)
            });
        (400..500).contains(&status)
            && (code == Some(409) || body.to_ascii_lowercase().contains("already exist"))
    }

    /// True when an OpenDrive 403 body indicates the hard per-file size limit,
    /// so it is a "file too large" rather than an authorization failure.
    fn message_is_file_size_limit(message: &str) -> bool {
        let m = message.to_lowercase();
        m.contains("file size limit")
            || m.contains("maximum allowed file size")
            || m.contains("file too large")
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T, ProviderError> {
        let resp =
            self.client.get(url).send().await.map_http_err(|e| {
                ProviderError::NetworkError(self.redact_session(&e.to_string()))
            })?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        resp.json::<T>()
            .await
            .map_http_err(|e| ProviderError::ParseError(self.redact_session(&e.to_string())))
    }

    async fn post_form<T: for<'de> Deserialize<'de>>(
        &self,
        endpoint: &str,
        params: &[(&str, String)],
    ) -> Result<T, ProviderError> {
        let body = {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            for (key, value) in params {
                serializer.append_pair(key, value);
            }
            serializer.finish()
        };

        let resp = self
            .client
            .post(self.endpoint(endpoint))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(self.redact_session(&e.to_string())))?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        resp.json::<T>()
            .await
            .map_http_err(|e| ProviderError::ParseError(self.redact_session(&e.to_string())))
    }

    async fn post_form_unit(
        &self,
        endpoint: &str,
        params: &[(&str, String)],
    ) -> Result<(), ProviderError> {
        let body = {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            for (key, value) in params {
                serializer.append_pair(key, value);
            }
            serializer.finish()
        };

        let resp = self
            .client
            .post(self.endpoint(endpoint))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(self.redact_session(&e.to_string())))?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        Ok(())
    }

    async fn folder_id_by_path(&self, path: &str) -> Result<String, ProviderError> {
        let normalized = normalize_path(path)?;
        if normalized == "/" {
            return Ok("0".to_string());
        }

        // Resolve against the ENCODED path: names a user could not otherwise
        // store are kept on the provider in their reversible encoded form, so
        // the path we look up must match what is stored. `normalize_path` stays
        // in the user's original form internally; encoding happens only here, at
        // the wire. (Decoding happens in the `*_to_entry` helpers.)
        let encoded = crate::restricted_chars::encode_path(ProviderType::OpenDrive, &normalized);
        let response: Result<FolderIdByPathResponse, ProviderError> = self
            .post_form(
                "folder/idbypath.json",
                &[("session_id", self.session_id.clone()), ("path", encoded)],
            )
            .await;
        let response = match response {
            Ok(response) => response,
            // OpenDrive also uses 400 for a missing or unsupported path.
            // It is not absence by itself. Ask the parent independently,
            // and only a successful exact listing can settle this lookup.
            Err(ProviderError::InvalidPath(_)) => {
                let (parent, name) = split_parent_child(&normalized);
                let parent_id = Box::pin(self.folder_id_by_path(&parent)).await?;
                let listing = self.list_folder_response(&parent_id).await?;
                let encoded_name =
                    crate::restricted_chars::encode_leaf(ProviderType::OpenDrive, &name);
                let found = listing
                    .folders
                    .iter()
                    .find(|f| f.name.as_deref() == Some(encoded_name.as_str()));
                if let Some(folder) = found {
                    return folder.folder_id.clone().ok_or_else(|| {
                        ProviderError::ParseError(
                            "Missing folder ID in exact parent listing".into(),
                        )
                    });
                }
                if listing.folders.iter().any(|f| f.name.is_none()) {
                    return Err(ProviderError::ParseError(
                        "Unnamed folder in parent listing".into(),
                    ));
                }
                return Err(ProviderError::NotFound(normalized));
            }
            Err(error) => return Err(error),
        };

        response
            .folder_id
            .or(response.folder_id_alt)
            .ok_or_else(|| ProviderError::ParseError("Missing FolderId in response".into()))
    }

    /// The folder id when `path` is a folder, `None` when OpenDrive answers it
    /// is not one (missing, or refused as a folder path), so the caller may
    /// try it as a file. A lookup that did not answer (timeout, 5xx, denial)
    /// is returned: read as "not a folder" it ends in a NotFound for a folder
    /// that exists, and NotFound is what skip guards and sync act on.
    async fn folder_id_if_folder(&self, path: &str) -> Result<Option<String>, ProviderError> {
        match self.folder_id_by_path(path).await {
            Ok(folder_id) => Ok(Some(folder_id)),
            Err(ProviderError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn file_id_by_path(&self, path: &str) -> Result<FileIdByPathResponse, ProviderError> {
        let normalized = normalize_path(path)?;
        // See `folder_id_by_path`: look the file up by its stored encoded path.
        let encoded = crate::restricted_chars::encode_path(ProviderType::OpenDrive, &normalized);
        self.post_form(
            "file/idbypath.json",
            &[("session_id", self.session_id.clone()), ("path", encoded)],
        )
        .await
    }

    async fn folder_info(&self, folder_id: &str) -> Result<FolderInfoResponse, ProviderError> {
        self.get_json(&self.endpoint(&format!(
            "folder/info.json/{}/{}",
            self.session_id, folder_id
        )))
        .await
    }

    async fn session_info(&self) -> Result<SessionInfoResponse, ProviderError> {
        self.get_json(&self.endpoint(&format!("session/info.json/{}", self.session_id)))
            .await
    }

    async fn user_info(&self) -> Result<UserInfoResponse, ProviderError> {
        self.get_json(&self.endpoint(&format!("users/info.json/{}", self.session_id)))
            .await
    }

    async fn list_folder_response(
        &self,
        folder_id: &str,
    ) -> Result<FolderListResponse, ProviderError> {
        self.get_json(&self.endpoint(&format!(
            "folder/list.json/{}/{}",
            self.session_id, folder_id
        )))
        .await
    }

    async fn find_file_in_parent_by_name(
        &self,
        path: &str,
    ) -> Result<OpenDriveFile, ProviderError> {
        let normalized = normalize_path(path)?;
        let (parent_path, file_name) = split_parent_child(&normalized);
        if file_name.is_empty() {
            return Err(ProviderError::InvalidPath("Missing file name".into()));
        }

        let folder_id = self.folder_id_by_path(&parent_path).await?;
        let response = self.list_folder_response(&folder_id).await?;

        // The listing returns names in their stored ENCODED form, so match
        // against the encoded leaf rather than the user's original spelling.
        let encoded_name =
            crate::restricted_chars::encode_leaf(ProviderType::OpenDrive, &file_name);
        response
            .files
            .into_iter()
            .find(|file| file.name.as_deref() == Some(encoded_name.as_str()))
            .ok_or(ProviderError::NotFound(normalized))
    }

    /// Whether the folder `parent` holds a file or a folder whose stored
    /// (encoded) name is `encoded_leaf`.
    async fn child_exists(&self, parent: &str, encoded_leaf: &str) -> Result<bool, ProviderError> {
        let folder_id = self.folder_id_by_path(parent).await?;
        let listing = self.list_folder_response(&folder_id).await?;
        let named = |name: &Option<String>| name.as_deref() == Some(encoded_leaf);
        Ok(listing.files.iter().any(|file| named(&file.name))
            || listing.folders.iter().any(|folder| named(&folder.name)))
    }

    async fn resolve_file_id(&self, path: &str) -> Result<String, ProviderError> {
        let normalized = normalize_path(path)?;

        match self.file_id_by_path(&normalized).await {
            Ok(file_lookup) => {
                if let Some(file_id) = file_lookup.file_id {
                    return Ok(file_id);
                }
            }
            // A 400 can be an unsupported path form, not proof of absence.
            // Only the independent exact parent listing below can settle it.
            Err(ProviderError::NotFound(_) | ProviderError::InvalidPath(_)) => {}
            Err(error) => return Err(error),
        }

        let file = self.find_file_in_parent_by_name(&normalized).await?;
        file.file_id.ok_or_else(|| {
            ProviderError::ParseError("Missing FileId in folder list response".into())
        })
    }

    async fn file_info(&self, file_id: &str) -> Result<FileInfoResponse, ProviderError> {
        let mut url =
            reqwest::Url::parse(&self.endpoint(&format!("file/info.json/{}", file_id)))
                .map_err(|e| ProviderError::InvalidConfig(self.redact_session(&e.to_string())))?;
        url.query_pairs_mut()
            .append_pair("session_id", &self.session_id);
        self.get_json(url.as_str()).await
    }

    /// Upload `local_path` to `remote_path`. `open_if_exists` is the flag of
    /// `upload/create_file.json`: true writes over a file of that name, false
    /// makes the server refuse it.
    async fn upload_file(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        open_if_exists: bool,
    ) -> Result<(), ProviderError> {
        // Proactive/reactive session handling is done by each `with_reauth` call below.
        let resolved = self.resolve_path(remote_path)?;
        let (parent_path, file_name) = split_parent_child(&resolved);
        if file_name.is_empty() {
            return Err(ProviderError::InvalidPath("Missing file name".into()));
        }
        // Store the new leaf under its reversible encoded form.
        let file_name = crate::restricted_chars::encode_leaf(ProviderType::OpenDrive, &file_name);

        let folder_id = self
            .with_reauth(|this| {
                let parent_path = parent_path.clone();
                Box::pin(async move { this.folder_id_by_path(&parent_path).await })
            })
            .await?;
        let metadata = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let file_size = metadata.len();
        let file_hash = self.compute_md5(local_path).await?;

        // The chunk reports its bytes as they go out; 100 percent waits until
        // the upload is closed (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
        progress.start();

        let created: CreateFileResponse = self
            .with_reauth(|this| {
                let folder_id = folder_id.clone();
                let file_name = file_name.clone();
                let file_hash = file_hash.clone();
                Box::pin(async move {
                    this.post_form(
                        "upload/create_file.json",
                        &[
                            ("session_id", this.session_id.clone()),
                            ("folder_id", folder_id),
                            ("file_name", file_name),
                            ("file_size", file_size.to_string()),
                            ("file_hash", file_hash),
                            ("open_if_exists", u8::from(open_if_exists).to_string()),
                        ],
                    )
                    .await
                })
            })
            .await?;

        let file_id = created
            .file_id
            .ok_or_else(|| ProviderError::ParseError("Missing FileId from create_file".into()))?;

        let opened: OpenUploadResponse = self
            .with_reauth(|this| {
                let file_id = file_id.clone();
                let file_hash = file_hash.clone();
                Box::pin(async move {
                    this.post_form(
                        "upload/open_file_upload.json",
                        &[
                            ("session_id", this.session_id.clone()),
                            ("file_id", file_id),
                            ("file_size", file_size.to_string()),
                            ("file_hash", file_hash),
                        ],
                    )
                    .await
                })
            })
            .await?;

        let require_compression = parse_boolish(
            opened
                .require_compression
                .as_ref()
                .or(created.require_compression.as_ref()),
        );
        let temp_location = opened
            .temp_location
            .or(created.temp_location)
            .ok_or_else(|| {
                ProviderError::ParseError("Missing TempLocation from upload flow".into())
            })?;
        let mut file_compressed = false;

        if file_size > 0 {
            file_compressed = self
                .upload_chunk(
                    &file_id,
                    &temp_location,
                    &file_name,
                    local_path,
                    require_compression,
                    &progress,
                )
                .await?;
        }

        let file_time = metadata
            .modified()
            .ok()
            .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs().to_string())
            .unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_secs().to_string())
                    .unwrap_or_else(|_| "0".to_string())
            });

        self.with_reauth(|this| {
            let file_id = file_id.clone();
            let temp_location = temp_location.clone();
            let file_time = file_time.clone();
            let file_hash = file_hash.clone();
            Box::pin(async move {
                this.post_form_unit(
                    "upload/close_file_upload.json",
                    &[
                        ("session_id", this.session_id.clone()),
                        ("file_id", file_id),
                        ("file_size", file_size.to_string()),
                        ("temp_location", temp_location),
                        ("file_time", file_time),
                        ("file_hash", file_hash),
                        (
                            "file_compressed",
                            if file_compressed { "1" } else { "0" }.to_string(),
                        ),
                    ],
                )
                .await
            })
        })
        .await?;

        // #252: apply the account's default privacy to the freshly uploaded
        // file, reusing the file_id we already hold (no extra resolve). This is
        // non-fatal: a failure warns but never changes the upload result.
        if let Some(level) = self.config.default_privacy {
            let level_value = level.to_api_value().to_string();
            let file_id_for_access = file_id.clone();
            if let Err(e) = self
                .with_reauth(|this| {
                    let file_id = file_id_for_access.clone();
                    let level_value = level_value.clone();
                    Box::pin(async move {
                        this.post_form_unit(
                            "file/access.json",
                            &[
                                ("session_id", this.session_id.clone()),
                                ("file_id", file_id),
                                ("file_ispublic", level_value),
                            ],
                        )
                        .await
                    })
                })
                .await
            {
                tracing::warn!(
                    "[OpenDrive] could not apply default privacy to '{}': {}",
                    remote_path,
                    e
                );
            }
        }

        progress.complete();

        self.last_activity = std::time::Instant::now();
        Ok(())
    }

    /// Move a file by downloading and uploading it, for accounts whose
    /// `file/move_copy.json` refuses `move`. With `overwrite` false the upload
    /// asks the server to refuse a name that is taken (`open_if_exists=0`):
    /// the destination was found free before, and a file that appeared there
    /// since must not be overwritten.
    async fn move_file_via_temp_copy(
        &mut self,
        from_path: &str,
        to_path: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        let unique_suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let temp_path = std::env::temp_dir()
            .join(format!(
                "aeroftp-opendrive-move-{}-{}.tmp",
                std::process::id(),
                unique_suffix
            ))
            .to_string_lossy()
            .into_owned();

        self.download(from_path, &temp_path, None).await?;
        let upload_result = self.upload_file(&temp_path, to_path, None, overwrite).await;
        let _ = tokio::fs::remove_file(&temp_path).await;
        upload_result?;
        self.delete(from_path).await
    }

    /// Rename or replace. With `overwrite` false an occupied destination is
    /// refused before anything changes (the `rename` contract). With it true
    /// (the `replace` contract) a file move asks the server to overwrite;
    /// a rename in place and a folder move have no such flag and are sent as
    /// they were before the check existed, so the server decides.
    async fn move_item(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        let from_resolved = self.resolve_path(from)?;
        let to_resolved = self.resolve_path(to)?;
        if from_resolved == "/" {
            return Err(ProviderError::InvalidPath(
                "Cannot rename root folder".into(),
            ));
        }

        let (from_parent_path, _) = split_parent_child(&from_resolved);
        let (to_parent_path, to_name) = split_parent_child(&to_resolved);
        if to_name.is_empty() {
            return Err(ProviderError::InvalidPath("Missing target name".into()));
        }
        // The new leaf is stored encoded (used for folder/file rename + move).
        let to_name = crate::restricted_chars::encode_leaf(ProviderType::OpenDrive, &to_name);
        if from_resolved == to_resolved {
            return Ok(());
        }

        // The trait promises no overwrite. `file/move_copy.json` and the
        // download+upload fallback below would both replace an existing file
        // at the destination, so an occupied destination is refused first.
        let occupied = !overwrite
            && self
                .with_reauth(|this| {
                    let to_parent_path = to_parent_path.clone();
                    let to_name = to_name.clone();
                    Box::pin(async move { this.child_exists(&to_parent_path, &to_name).await })
                })
                .await?;
        if occupied {
            return Err(ProviderError::AlreadyExists(to.to_string()));
        }

        // Folder rename/move path
        let folder_result = self
            .with_reauth(|this| {
                let from_resolved = from_resolved.clone();
                let to_parent_path = to_parent_path.clone();
                let to_name = to_name.clone();
                let from_parent_path = from_parent_path.clone();
                Box::pin(async move {
                    // Only a proven "not a folder" falls through to the file
                    // path; a server, auth or parse error stays an error, or
                    // an existing folder would end in NotFound below.
                    let folder_id = match this.folder_id_if_folder(&from_resolved).await? {
                        Some(id) => id,
                        None => return Ok::<Option<()>, ProviderError>(None),
                    };
                    if from_parent_path == to_parent_path {
                        this.post_form_unit(
                            "folder/rename.json",
                            &[
                                ("session_id", this.session_id.clone()),
                                ("folder_id", folder_id),
                                ("folder_name", to_name),
                            ],
                        )
                        .await?;
                    } else {
                        let to_parent_id = this.folder_id_by_path(&to_parent_path).await?;
                        this.post_form_unit(
                            "folder/move_copy.json",
                            &[
                                ("session_id", this.session_id.clone()),
                                ("folder_id", folder_id),
                                ("dst_folder_id", to_parent_id),
                                ("move", "true".to_string()),
                                ("new_folder_name", to_name),
                            ],
                        )
                        .await?;
                    }
                    Ok(Some(()))
                })
            })
            .await?;

        if folder_result.is_some() {
            return Ok(());
        }

        // File rename/move path
        let move_result: Result<(), ProviderError> = self
            .with_reauth(|this| {
                let from_resolved = from_resolved.clone();
                let from_parent_path = from_parent_path.clone();
                let to_parent_path = to_parent_path.clone();
                let to_name = to_name.clone();
                Box::pin(async move {
                    let file_id = this.resolve_file_id(&from_resolved).await?;

                    if from_parent_path == to_parent_path {
                        this.post_form_unit(
                            "file/rename.json",
                            &[
                                ("session_id", this.session_id.clone()),
                                ("file_id", file_id),
                                ("new_file_name", to_name),
                            ],
                        )
                        .await?;
                        return Ok(());
                    }

                    let to_parent_id = this.folder_id_by_path(&to_parent_path).await?;
                    this.post_form_unit(
                        "file/move_copy.json",
                        &[
                            ("session_id", this.session_id.clone()),
                            ("src_file_id", file_id),
                            ("dst_folder_id", to_parent_id),
                            ("move", "true".to_string()),
                            ("overwrite_if_exists", overwrite.to_string()),
                            ("new_file_name", to_name),
                        ],
                    )
                    .await
                })
            })
            .await;

        match move_result {
            Ok(()) => Ok(()),
            Err(ProviderError::InvalidPath(message))
                // Kept as text (#1506 row 164): OpenDrive's error.code is 400 for every invalid argument.
                if message.contains("Invalid value specified for `move`") =>
            {
                self.move_file_via_temp_copy(&from_resolved, &to_resolved, overwrite)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    fn folder_to_entry(&self, folder: OpenDriveFolder, parent: &str) -> RemoteEntry {
        let raw_name = folder.name.unwrap_or_else(|| "Unnamed Folder".to_string());
        // Decode the stored name back to the user's original spelling.
        let name = crate::restricted_chars::decode_leaf(ProviderType::OpenDrive, &raw_name);
        let path = if parent == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent.trim_end_matches('/'), name)
        };
        let mut entry = RemoteEntry::directory(name, path);
        entry.modified = parse_timestamp_to_iso(folder.date_modified.as_ref());
        if let Some(folder_id) = folder.folder_id {
            entry
                .metadata
                .insert("opendrive_folder_id".into(), folder_id);
        }
        if let Some(link) = folder.link {
            entry.metadata.insert("opendrive_link".into(), link);
        }
        if let Some(encrypted) = folder.encrypted {
            entry
                .metadata
                .insert("opendrive_encrypted".into(), encrypted);
        }
        let access_raw = parse_u64_value(folder.access.as_ref());
        entry
            .metadata
            .insert("opendrive_access".into(), access_raw.to_string());
        if let Some(token) = access_to_permissions(access_raw) {
            entry.permissions = Some(token.to_string());
        }
        entry
    }

    fn file_to_entry(&self, file: OpenDriveFile, parent: &str) -> RemoteEntry {
        let raw_name = file.name.unwrap_or_else(|| "Unnamed File".to_string());
        let name = crate::restricted_chars::decode_leaf(ProviderType::OpenDrive, &raw_name);
        let path = if parent == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent.trim_end_matches('/'), name)
        };
        let mut entry = RemoteEntry::file(name, path, parse_u64_value(file.size.as_ref()));
        entry.modified = parse_timestamp_to_iso(file.date_modified.as_ref());
        entry.mime_type = file.extension.clone();
        if let Some(file_id) = file.file_id {
            entry.metadata.insert("opendrive_file_id".into(), file_id);
        }
        if let Some(link) = file.link {
            entry.metadata.insert("opendrive_link".into(), link);
        }
        if let Some(download_link) = file.download_link {
            entry
                .metadata
                .insert("opendrive_download_link".into(), download_link);
        }
        if let Some(streaming_link) = file.streaming_link {
            entry
                .metadata
                .insert("opendrive_streaming_link".into(), streaming_link);
        }
        if let Some(thumb_link) = file.thumb_link {
            entry
                .metadata
                .insert("opendrive_thumb_link".into(), thumb_link);
        }
        if let Some(file_hash) = file.file_hash {
            entry
                .metadata
                .insert("opendrive_file_hash".into(), file_hash);
        }
        let access_raw = parse_u64_value(file.access.as_ref());
        entry
            .metadata
            .insert("opendrive_access".into(), access_raw.to_string());
        if let Some(token) = access_to_permissions(access_raw) {
            entry.permissions = Some(token.to_string());
        }
        entry
    }

    async fn compute_md5(&self, local_path: &str) -> Result<String, ProviderError> {
        use tokio::io::AsyncReadExt;

        let mut file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let mut hasher = Md5::new();
        let mut buffer = vec![0_u8; 64 * 1024];

        loop {
            let read = file
                .read(&mut buffer)
                .await
                .map_err(ProviderError::IoError)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }

        Ok(format!("{:x}", hasher.finalize()))
    }

    async fn upload_chunk(
        &self,
        file_id: &str,
        temp_location: &str,
        file_name: &str,
        local_path: &str,
        require_compression: bool,
        progress: &super::upload_progress::UploadProgress,
    ) -> Result<bool, ProviderError> {
        let (body_bytes, compressed) = if require_compression {
            let bytes = tokio::fs::read(local_path)
                .await
                .map_err(ProviderError::IoError)?;
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
            encoder
                .write_all(&bytes)
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            let compressed_bytes = encoder
                .finish()
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            (compressed_bytes, true)
        } else {
            (
                tokio::fs::read(local_path)
                    .await
                    .map_err(ProviderError::IoError)?,
                false,
            )
        };
        let chunk_len = body_bytes.len() as u64;
        let chunk_size = chunk_len.to_string();
        // A compressed chunk is smaller than the file: its bytes are counted
        // as their share of the file.
        let body_part = multipart::Part::stream_with_length(
            progress
                .for_wire(chunk_len)
                .bytes_body(bytes::Bytes::from(body_bytes)),
            chunk_len,
        )
        .file_name(file_name.to_string());

        let mut url = reqwest::Url::parse(&self.endpoint(&format!(
            "upload/upload_file_chunk2.json/{}/{}",
            self.session_id, file_id
        )))
        .map_err(|e| ProviderError::InvalidConfig(self.redact_session(&e.to_string())))?;

        url.query_pairs_mut()
            .append_pair("temp_location", temp_location)
            .append_pair("chunk_offset", "0")
            .append_pair("chunk_size", &chunk_size);

        let form = multipart::Form::new().part("file_data", body_part);

        let resp = self
            .client
            .post(url)
            .multipart(form)
            .send()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(self.redact_session(&e.to_string())))?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        Ok(compressed)
    }

    async fn stat_file_or_folder(&self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let normalized = normalize_path(path)?;
        if normalized == "/" {
            return Ok(RemoteEntry::directory("/".to_string(), "/".to_string()));
        }

        if let Some(folder_id) = self.folder_id_if_folder(&normalized).await? {
            let info = self.folder_info(&folder_id).await?;
            let (parent, _) = split_parent_child(&normalized);
            return Ok(self.folder_to_entry(
                OpenDriveFolder {
                    folder_id: info.folder_id,
                    name: info.name,
                    date_modified: info.date_modified,
                    access: info.access,
                    link: info.link,
                    encrypted: info.encrypted,
                },
                &parent,
            ));
        }

        let file_id = self.resolve_file_id(&normalized).await?;
        let info = self.file_info(&file_id).await?;
        let (parent, _) = split_parent_child(&normalized);
        Ok(self.file_to_entry(
            OpenDriveFile {
                file_id: info.file_id,
                name: info.name,
                extension: info.extension,
                size: info.size,
                date_modified: info.date_modified,
                access: info.access,
                download_link: info.download_link,
                streaming_link: info.streaming_link,
                thumb_link: info.thumb_link,
                file_hash: info.file_hash,
                link: info.link,
            },
            &parent,
        ))
    }

    async fn delete_unit_relative(&self, relative_path: &str) -> Result<(), ProviderError> {
        let resp = self
            .client
            .delete(self.endpoint(relative_path))
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(self.redact_session(&e.to_string())))?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        Ok(())
    }

    fn trash_folder_to_entry(&self, folder: OpenDriveTrashFolder) -> RemoteEntry {
        let raw_name = folder.name.unwrap_or_else(|| "Unnamed Folder".to_string());
        let name = crate::restricted_chars::decode_leaf(ProviderType::OpenDrive, &raw_name);
        let mut entry = RemoteEntry::directory(name.clone(), format!("/Trash/{}", name));
        entry.modified = parse_timestamp_to_iso(folder.date_trashed.as_ref())
            .or_else(|| parse_timestamp_to_iso(folder.date_modified.as_ref()));
        if let Some(folder_id) = folder.folder_id {
            entry.metadata.insert("opendrive_item_id".into(), folder_id);
        }
        entry
            .metadata
            .insert("opendrive_trash_type".into(), "folder".into());
        if let Some(link) = folder.link {
            entry.metadata.insert("opendrive_link".into(), link);
        }
        entry.metadata.insert(
            "opendrive_access".into(),
            parse_u64_value(folder.access.as_ref()).to_string(),
        );
        entry.metadata.insert(
            "opendrive_encrypted".into(),
            parse_u64_value(folder.encrypted.as_ref()).to_string(),
        );
        entry
    }

    fn trash_file_to_entry(&self, file: OpenDriveTrashFile) -> RemoteEntry {
        let raw_name = file.name.unwrap_or_else(|| "Unnamed File".to_string());
        let name = crate::restricted_chars::decode_leaf(ProviderType::OpenDrive, &raw_name);
        let mut entry = RemoteEntry::file(
            name.clone(),
            format!("/Trash/{}", name),
            parse_u64_value(file.size.as_ref()),
        );
        entry.modified = parse_timestamp_to_iso(file.date_trashed.as_ref())
            .or_else(|| parse_timestamp_to_iso(file.date_modified.as_ref()));
        entry.mime_type = file.extension.clone();
        if let Some(file_id) = file.file_id {
            entry.metadata.insert("opendrive_item_id".into(), file_id);
        }
        entry
            .metadata
            .insert("opendrive_trash_type".into(), "file".into());
        if let Some(link) = file.link {
            entry.metadata.insert("opendrive_link".into(), link);
        }
        if let Some(thumb_link) = file.thumb_link {
            entry
                .metadata
                .insert("opendrive_thumb_link".into(), thumb_link);
        }
        entry.metadata.insert(
            "opendrive_access".into(),
            parse_u64_value(file.access.as_ref()).to_string(),
        );
        entry.metadata.insert(
            "opendrive_encrypted".into(),
            parse_u64_value(file.encrypted.as_ref()).to_string(),
        );
        entry
    }

    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let response: TrashListResponse = self
            .get_json(&self.endpoint(&format!("folder/trashlist.json/{}", self.session_id)))
            .await?;

        let mut entries = Vec::with_capacity(response.folders.len() + response.files.len());
        for folder in response.folders {
            entries.push(self.trash_folder_to_entry(folder));
        }
        for file in response.files {
            entries.push(self.trash_file_to_entry(file));
        }
        Ok(entries)
    }

    pub async fn restore_from_trash(
        &mut self,
        item_id: &str,
        is_dir: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        if is_dir {
            self.post_form_unit(
                "folder/restore.json",
                &[
                    ("session_id", self.session_id.clone()),
                    ("folder_id", item_id.to_string()),
                ],
            )
            .await
        } else {
            self.post_form_unit(
                "file/restore.json",
                &[
                    ("session_id", self.session_id.clone()),
                    ("file_id", item_id.to_string()),
                ],
            )
            .await
        }
    }

    pub async fn permanent_delete_from_trash(
        &mut self,
        item_id: &str,
        is_dir: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        if is_dir {
            self.post_form_unit(
                "folder/remove.json",
                &[
                    ("session_id", self.session_id.clone()),
                    ("folder_id", item_id.to_string()),
                ],
            )
            .await
        } else {
            self.delete_unit_relative(&format!("file.json/{}/{}", self.session_id, item_id))
                .await
        }
    }

    pub async fn empty_trash(&mut self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        self.delete_unit_relative(&format!("folder/trash.json/{}", self.session_id))
            .await
    }

    pub async fn set_file_privacy(
        &mut self,
        path: &str,
        is_public: bool,
    ) -> Result<(), ProviderError> {
        let level = if is_public {
            OpenDriveAccessLevel::Public
        } else {
            OpenDriveAccessLevel::Private
        };
        self.set_file_access(path, level).await
    }

    pub async fn set_file_access(
        &mut self,
        path: &str,
        level: OpenDriveAccessLevel,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path)?;
        let level_value = level.to_api_value().to_string();

        self.with_reauth(|this| {
            let resolved = resolved.clone();
            let level_value = level_value.clone();
            Box::pin(async move {
                let file_id = this.resolve_file_id(&resolved).await?;
                this.post_form_unit(
                    "file/access.json",
                    &[
                        ("session_id", this.session_id.clone()),
                        ("file_id", file_id),
                        ("file_ispublic", level_value),
                    ],
                )
                .await
            })
        })
        .await
    }

    pub async fn set_folder_privacy(
        &mut self,
        path: &str,
        is_public: bool,
    ) -> Result<(), ProviderError> {
        let level = if is_public {
            OpenDriveAccessLevel::Public
        } else {
            OpenDriveAccessLevel::Private
        };
        self.set_folder_access(path, level).await
    }

    pub async fn set_folder_access(
        &mut self,
        path: &str,
        level: OpenDriveAccessLevel,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path)?;
        let folder_is_public = level.to_api_value().to_string();

        self.with_reauth(|this| {
            let resolved = resolved.clone();
            let folder_is_public = folder_is_public.to_string();
            Box::pin(async move {
                let folder_id = this.folder_id_by_path(&resolved).await?;
                this.post_form_unit(
                    "folder/setaccess.json",
                    &[
                        ("session_id", this.session_id.clone()),
                        ("folder_id", folder_id),
                        ("folder_is_public", folder_is_public),
                        ("with_child_files", "true".to_string()),
                    ],
                )
                .await
            })
        })
        .await
    }
}

#[async_trait]
impl StorageProvider for OpenDriveProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::OpenDrive
    }

    fn display_name(&self) -> String {
        "OpenDrive".to_string()
    }

    fn account_email(&self) -> Option<String> {
        self.account_name.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self.account_id?;
        self.connected
            .then(|| serde_json::json!(["opendrive", account_id.to_string()]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_name = None;
        self.session_id.clear();
        let response: LoginResponse = self
            .post_form(
                "session/login.json",
                &[
                    ("username", self.config.username.clone()),
                    ("passwd", self.config.password.expose_secret().to_string()),
                    ("version", "2.9.7".to_string()),
                    ("partner_id", String::new()),
                ],
            )
            .await?;

        self.session_id = response
            .session_id
            .ok_or_else(|| ProviderError::AuthenticationFailed("Missing SessionID".into()))?;
        let account_name = response.user_name;
        let account_id = response.user_id;
        let user_plan = response.user_plan;
        self.last_activity = std::time::Instant::now();

        if let Some(initial_path) = &self.config.initial_path {
            let initial: Result<String, ProviderError> = async {
                let normalized = normalize_path(initial_path)?;
                let _ = self.folder_id_by_path(&normalized).await?;
                Ok(normalized)
            }
            .await;
            match initial {
                Ok(normalized) => self.current_path = normalized,
                Err(error) => {
                    self.session_id.clear();
                    return Err(error);
                }
            }
        }

        self.account_name = account_name;
        self.account_id = account_id;
        self.user_plan = user_plan;
        self.connected = true;
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        if !self.session_id.is_empty() {
            let _ = self
                .post_form_unit(
                    "session/logout.json",
                    &[("session_id", self.session_id.clone())],
                )
                .await;
        }

        self.connected = false;
        self.session_id.clear();
        self.account_id = None;
        self.account_name = None;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let resolved = self.resolve_path(path)?;
        let response: FolderListResponse = self
            .with_reauth(|this| {
                let resolved = resolved.clone();
                Box::pin(async move {
                    let folder_id = this.folder_id_by_path(&resolved).await?;
                    this.get_json(&this.endpoint(&format!(
                        "folder/list.json/{}/{}",
                        this.session_id, folder_id
                    )))
                    .await
                })
            })
            .await?;

        self.last_activity = std::time::Instant::now();
        let mut entries = Vec::with_capacity(response.folders.len() + response.files.len());
        for folder in response.folders {
            entries.push(self.folder_to_entry(folder, &resolved));
        }
        for file in response.files {
            entries.push(self.file_to_entry(file, &resolved));
        }
        Ok(entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path)?;
        self.with_reauth(|this| {
            let resolved = resolved.clone();
            Box::pin(async move {
                this.folder_id_by_path(&resolved).await?;
                Ok(())
            })
        })
        .await?;
        self.current_path = resolved;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path == "/" {
            return Ok(());
        }
        let (parent, _) = split_parent_child(&self.current_path);
        self.current_path = if parent.is_empty() {
            "/".to_string()
        } else {
            parent
        };
        Ok(())
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path)?;

        // Resolve file_id with reauth protection; the actual stream is read once.
        let (file_id, resp) = self
            .with_reauth(|this| {
                let resolved = resolved.clone();
                Box::pin(async move {
                    let file_id = this.resolve_file_id(&resolved).await?;
                    let mut url = reqwest::Url::parse(
                        &this.endpoint(&format!("download/file.json/{}", file_id)),
                    )
                    .map_err(|e| {
                        ProviderError::InvalidConfig(this.redact_session(&e.to_string()))
                    })?;
                    url.query_pairs_mut()
                        .append_pair("session_id", &this.session_id);

                    let resp = this.client.get(url).send().await.map_http_err(|e| {
                        ProviderError::TransferFailed(this.redact_session(&e.to_string()))
                    })?;

                    if !resp.status().is_success() {
                        return Err(this.parse_error(resp).await);
                    }
                    Ok((file_id, resp))
                })
            })
            .await?;
        let _ = file_id; // retained for potential future use (progress events)

        let total = resp.content_length().unwrap_or(0);
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        use futures_util::StreamExt;

        let mut downloaded = 0_u64;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(self.redact_session(&e.to_string()))
            })?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(ProviderError::IoError)?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = on_progress {
                cb(downloaded, total);
            }
        }
        atomic.commit().await.map_err(ProviderError::IoError)?;
        self.last_activity = std::time::Instant::now();
        Ok(())
    }

    fn supports_resume(&self) -> bool {
        true
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path)?;

        let url_str = self
            .with_reauth(|this| {
                let resolved = resolved.clone();
                Box::pin(async move {
                    let file_id = this.resolve_file_id(&resolved).await?;
                    let mut url = reqwest::Url::parse(
                        &this.endpoint(&format!("download/file.json/{}", file_id)),
                    )
                    .map_err(|e| {
                        ProviderError::InvalidConfig(this.redact_session(&e.to_string()))
                    })?;
                    url.query_pairs_mut()
                        .append_pair("session_id", &this.session_id);
                    Ok::<String, ProviderError>(url.to_string())
                })
            })
            .await?;

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "opendrive",
                &self.endpoint(""),
                &self.config.username,
                &resolved,
            ),
            |range_header| {
                let mut req = self.client.get(&url_str);
                if let Some(range) = range_header {
                    req = req.header("Range", range);
                }
                req
            },
            on_progress,
        )
        .await
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let resolved = self.resolve_path(remote_path)?;

        let resp = self
            .with_reauth(|this| {
                let resolved = resolved.clone();
                Box::pin(async move {
                    let file_id = this.resolve_file_id(&resolved).await?;
                    let mut url = reqwest::Url::parse(
                        &this.endpoint(&format!("download/file.json/{}", file_id)),
                    )
                    .map_err(|e| {
                        ProviderError::InvalidConfig(this.redact_session(&e.to_string()))
                    })?;
                    url.query_pairs_mut()
                        .append_pair("session_id", &this.session_id);

                    let resp = this.client.get(url).send().await.map_http_err(|e| {
                        ProviderError::TransferFailed(this.redact_session(&e.to_string()))
                    })?;

                    if !resp.status().is_success() {
                        return Err(this.parse_error(resp).await);
                    }
                    Ok(resp)
                })
            })
            .await?;

        response_bytes_with_limit(resp, MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.upload_file(local_path, remote_path, on_progress, true)
            .await
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path)?;
        if resolved == "/" {
            return Ok(());
        }
        let (parent_path, folder_name) = split_parent_child(&resolved);
        if folder_name.is_empty() {
            return Err(ProviderError::InvalidPath("Missing folder name".into()));
        }
        let folder_name =
            crate::restricted_chars::encode_leaf(ProviderType::OpenDrive, &folder_name);
        // #252: new folders inherit the account's default privacy. Unset keeps
        // the previous hardcoded "0" (Private).
        let folder_is_public = self
            .config
            .default_privacy
            .map(|l| l.to_api_value())
            .unwrap_or("0")
            .to_string();

        self.with_reauth(|this| {
            let parent_path = parent_path.clone();
            let folder_name = folder_name.clone();
            let folder_is_public = folder_is_public.clone();
            Box::pin(async move {
                let parent_id = this.folder_id_by_path(&parent_path).await?;
                let _: CreateFolderResponse = this
                    .post_form(
                        "folder.json",
                        &[
                            ("session_id", this.session_id.clone()),
                            ("folder_name", folder_name),
                            ("folder_sub_parent", parent_id),
                            ("folder_is_public", folder_is_public),
                        ],
                    )
                    .await?;
                Ok(())
            })
        })
        .await
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path)?;
        self.with_reauth(|this| {
            let resolved = resolved.clone();
            Box::pin(async move {
                let file_id = this.resolve_file_id(&resolved).await?;
                this.post_form_unit(
                    "file/trash.json",
                    &[
                        ("session_id", this.session_id.clone()),
                        ("file_id", file_id),
                    ],
                )
                .await
            })
        })
        .await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        self.rmdir_recursive(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path)?;
        if resolved == "/" {
            return Err(ProviderError::InvalidPath(
                "Cannot remove root folder".into(),
            ));
        }
        self.with_reauth(|this| {
            let resolved = resolved.clone();
            Box::pin(async move {
                let folder_id = this.folder_id_by_path(&resolved).await?;
                this.post_form_unit(
                    "folder/trash.json",
                    &[
                        ("session_id", this.session_id.clone()),
                        ("folder_id", folder_id),
                    ],
                )
                .await
            })
        })
        .await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // OpenDrive trash entries carry opendrive_item_id and
        // opendrive_trash_type ("file"|"folder") in metadata. Match by
        // basename and dispatch to the inherent helper.
        let basename = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(path);
        if basename.is_empty() {
            return Ok(false);
        }
        let trashed = self.list_trash().await?;
        let target = trashed.iter().find(|e| e.name == basename).and_then(|e| {
            let id = e.metadata.get("opendrive_item_id")?;
            let kind = e.metadata.get("opendrive_trash_type")?;
            Some((id.clone(), kind == "folder"))
        });
        match target {
            Some((id, is_dir)) => {
                self.permanent_delete_from_trash(&id, is_dir).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_item(from, to, false).await
    }

    /// A file move into another folder with `overwrite_if_exists=true`: see
    /// `move_item`. In one folder OpenDrive only renames (`file/rename.json`),
    /// which has no overwrite and refuses a taken name with 409.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_item(from, to, true).await
    }

    /// No. The callers that need atomicity (CLI `edit`, MCP `remote_edit`,
    /// the crypt marker paths) stage their temporary next to the target, and
    /// a replace in one folder is a `file/rename.json`, which refuses the
    /// taken name: the edit uploaded its temporary and then failed with 409
    /// (found live on 2026-09-26). Answering no makes them refuse before they
    /// write anything. A replace across folders still lands in one step.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        self.stat_file_or_folder(path).await
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        Ok(self.stat(path).await?.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        // Proactively refresh session if idle too long (50 min threshold)
        if self.last_activity.elapsed() > std::time::Duration::from_secs(50 * 60) {
            self.reauth().await?;
        } else {
            let _: SessionInfoResponse = self.session_info().await?;
            self.last_activity = std::time::Instant::now();
        }
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let info: SessionInfoResponse = self.session_info().await?;
        let mut parts = vec!["OpenDrive".to_string()];
        if let Some(name) = info
            .drive_name
            .or(info.user_name)
            .or(self.account_name.clone())
        {
            parts.push(name);
        }
        if let Some(plan) = info.user_plan.or(self.user_plan.clone()) {
            parts.push(format!("({})", plan));
        }
        Ok(parts.join(" "))
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: false,
            supports_permissions: false,
            available_permissions: vec![],
            ..Default::default()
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

        let resolved = self.resolve_path(path)?;
        let expiry = chrono::Utc::now()
            + chrono::Duration::seconds(
                options.expires_in_secs.unwrap_or(365 * 24 * 60 * 60) as i64
            );
        let expiry_date = expiry.format("%Y-%m-%d").to_string();
        let expires_at_str = expiry.to_rfc3339();

        if let Some(folder_id) = self.folder_id_if_folder(&resolved).await? {
            let response: ExpiringFolderLinkResponse = self
                .get_json(&self.endpoint(&format!(
                    "folder/expiringlink.json/{}/{}/0/{}/1",
                    self.session_id, expiry_date, folder_id
                )))
                .await?;
            let url = response
                .link
                .ok_or_else(|| ProviderError::ParseError("Missing folder expiring link".into()))?;
            return Ok(ShareLinkResult {
                url,
                password: None,
                expires_at: Some(expires_at_str),
            });
        }

        let file_id = self.resolve_file_id(&resolved).await?;
        let response: ExpiringFileLinkResponse = self
            .get_json(&self.endpoint(&format!(
                "file/expiringlink.json/{}/{}/0/{}/1",
                self.session_id, expiry_date, file_id
            )))
            .await?;

        let url = response
            .download_link
            .or(response.link)
            .or(response.streaming_link)
            .ok_or_else(|| ProviderError::ParseError("Missing file expiring link".into()))?;

        Ok(ShareLinkResult {
            url,
            password: None,
            expires_at: Some(expires_at_str),
        })
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let info = self.user_info().await?;
        if let Some(user_id) = info.user_id {
            self.account_id = Some(user_id);
        }
        if self.account_name.is_none() {
            self.account_name = info.user_name.clone();
        }
        if self.user_plan.is_none() {
            self.user_plan = info.user_plan.clone();
        }

        let total_raw = parse_u64_value(info.max_storage.as_ref());
        let used_raw = parse_u64_value(info.storage_used.as_ref());

        if total_raw == 0 {
            return Err(ProviderError::ParseError(
                "OpenDrive users/info did not return MaxStorage".into(),
            ));
        }

        // OpenDrive reports MaxStorage in MiB and StorageUsed in bytes.
        // Verified live against the dashboard: MaxStorage=5120 => 5 GB, StorageUsed=64314 => 63 KB.
        let total = total_raw.saturating_mul(1024 * 1024);
        let used = used_raw;

        Ok(StorageInfo {
            used,
            total,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path)?;
        let file_id = self.resolve_file_id(&resolved).await?;
        let info = self.file_info(&file_id).await?;
        let thumb_url = info.thumb_link.unwrap_or_else(|| {
            format!(
                "{}/api/file/thumb.json/{}?session_id={}",
                self.api_base.trim_end_matches("/api/v1"),
                file_id,
                self.session_id
            )
        });

        let resp =
            self.client.get(&thumb_url).send().await.map_http_err(|e| {
                ProviderError::NetworkError(self.redact_session(&e.to_string()))
            })?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let bytes = resp
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(self.redact_session(&e.to_string())))?;

        Ok(format!("data:image/jpeg;base64,{}", BASE64.encode(&bytes)))
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: OPENDRIVE_MULTIPART_THRESHOLD,
            multipart_part_size: OPENDRIVE_MULTIPART_PART_SIZE,
            // OpenDrive's upload_file_chunk2 protocol is STRICTLY SEQUENTIAL: the
            // server tracks an `uploaded` byte counter and rejects any chunk whose
            // chunk_offset != uploaded (HTTP 400 "Incorrect chunk offset", #368).
            // See the official sample test_file_upload_chunked.php ($n starts at 0
            // and is incremented by each chunk length, in order). Parts must be
            // dispatched one at a time, in offset order, so the fan-out is 1.
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("md5".to_string()),
            ..Default::default()
        }
    }

    // Shaped-graph multipart trait wiring (S3-T04).
    //
    // OpenDrive's chunked-upload protocol is a 4-step session:
    //   1. `upload/create_file.json` POST form (session_id, folder_id,
    //      file_name, file_size, file_hash) returns the `file_id` and a
    //      `temp_location` URL the chunks are POSTed against.
    //   2. `upload/open_file_upload.json` POST form (session_id, file_id,
    //      file_size, file_hash) confirms the upload window and may return
    //      a fresh `temp_location` overriding step 1's.
    //   3. `upload/upload_file_chunk2.json/{session_id}/{file_id}` accepts
    //      multipart form bodies with `file_data`, `temp_location`,
    //      `chunk_offset`, `chunk_size`. Chunks MUST be sent sequentially in
    //      ascending offset order: the server rejects a chunk whose offset is
    //      not the running total of bytes received so far (#368).
    //   4. `upload/close_file_upload.json` finalises the upload.
    //
    // The multipart trait path forces `file_compressed=0` (the chunked
    // body is raw bytes), which is allowed regardless of the server's
    // `require_compression` hint - that hint only matters for the
    // legacy single-shot path that gzips the whole file in memory.
    //
    // `begin_multipart_upload` requires `local_source_path` to compute
    // the file MD5 hash up-front (OpenDrive rejects `create_file`
    // without one). The trait sig was extended in S2 for exactly this
    // class of pre-commit-hash backends.
    async fn begin_multipart_upload(
        &mut self,
        remote_path: &str,
        total_size: u64,
        _content_type: Option<&str>,
        local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if total_size == 0 {
            return Err(ProviderError::Other(
                "OpenDrive multipart upload requires non-zero total_size".to_string(),
            ));
        }
        let local_path = local_source_path.ok_or_else(|| {
            ProviderError::Other(
                "OpenDrive multipart requires local_source_path for the file MD5 hash".to_string(),
            )
        })?;

        let resolved = self.resolve_path(remote_path)?;
        let (parent_path, file_name) = split_parent_child(&resolved);
        if file_name.is_empty() {
            return Err(ProviderError::InvalidPath("Missing file name".into()));
        }
        let file_name = crate::restricted_chars::encode_leaf(ProviderType::OpenDrive, &file_name);

        let folder_id = self
            .with_reauth(|this| {
                let parent_path = parent_path.clone();
                Box::pin(async move { this.folder_id_by_path(&parent_path).await })
            })
            .await?;

        let file_hash = self.compute_md5(local_path).await?;

        let created: CreateFileResponse = self
            .with_reauth(|this| {
                let folder_id = folder_id.clone();
                let file_name = file_name.clone();
                let file_hash = file_hash.clone();
                Box::pin(async move {
                    this.post_form(
                        "upload/create_file.json",
                        &[
                            ("session_id", this.session_id.clone()),
                            ("folder_id", folder_id),
                            ("file_name", file_name),
                            ("file_size", total_size.to_string()),
                            ("file_hash", file_hash),
                            ("open_if_exists", "1".to_string()),
                        ],
                    )
                    .await
                })
            })
            .await?;

        let file_id = created
            .file_id
            .ok_or_else(|| ProviderError::ParseError("Missing FileId from create_file".into()))?;

        let opened: OpenUploadResponse = self
            .with_reauth(|this| {
                let file_id = file_id.clone();
                let file_hash = file_hash.clone();
                Box::pin(async move {
                    this.post_form(
                        "upload/open_file_upload.json",
                        &[
                            ("session_id", this.session_id.clone()),
                            ("file_id", file_id),
                            ("file_size", total_size.to_string()),
                            ("file_hash", file_hash),
                        ],
                    )
                    .await
                })
            })
            .await?;

        let temp_location = opened
            .temp_location
            .or(created.temp_location)
            .ok_or_else(|| {
                ProviderError::ParseError("Missing TempLocation from upload flow".into())
            })?;

        let meta = OpenDriveMultipartMeta {
            file_id,
            temp_location,
            file_hash,
            name: file_name,
            total: total_size,
            part: opendrive_runner_part_size(total_size),
        };
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // DAG-P2-05: OpenDrive upload_file_chunk2 is a single multipart POST with a
    // known chunk_size and no whole-part hashing, so stream the part body one
    // bounded window at a time instead of buffering the whole part in memory.
    fn multipart_streams_part_body(&self) -> bool {
        true
    }

    async fn upload_part(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        data: Vec<u8>,
    ) -> Result<UploadedPart, ProviderError> {
        self.upload_part_body(
            handle,
            part_number,
            crate::transfer_multipart::PartBody::owned(data),
        )
        .await
    }

    async fn upload_part_body(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        body: crate::transfer_multipart::PartBody,
    ) -> Result<UploadedPart, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if part_number == 0 {
            return Err(ProviderError::Other(
                "OpenDrive upload_part requires 1-based part_number".to_string(),
            ));
        }
        let part_len = body.len();
        if part_len == 0 {
            return Err(ProviderError::Other(
                "OpenDrive upload_part received empty data".to_string(),
            ));
        }
        let meta = OpenDriveMultipartMeta::decode(&handle.upload_id)?;
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(part_len)
            .ok_or_else(|| ProviderError::Other("OpenDrive part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "OpenDrive part {} exceeds declared total: offset {} + len {} > total {}",
                part_number, offset, part_len, meta.total
            )));
        }
        let chunk_size = part_len.to_string();
        let chunk_offset = offset.to_string();
        let body_part = multipart::Part::stream_with_length(body.into_reqwest_body(), part_len)
            .file_name(meta.name.clone());

        let mut url = reqwest::Url::parse(&self.endpoint(&format!(
            "upload/upload_file_chunk2.json/{}/{}",
            self.session_id, meta.file_id
        )))
        .map_err(|e| ProviderError::InvalidConfig(self.redact_session(&e.to_string())))?;
        url.query_pairs_mut()
            .append_pair("temp_location", &meta.temp_location)
            .append_pair("chunk_offset", &chunk_offset)
            .append_pair("chunk_size", &chunk_size);

        let form = multipart::Form::new().part("file_data", body_part);
        let resp = self
            .client
            .post(url)
            .multipart(form)
            .send()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(self.redact_session(&e.to_string())))?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }
        Ok(UploadedPart {
            part_number,
            etag: String::new(),
        })
    }

    async fn complete_multipart_upload(
        &mut self,
        handle: MultipartHandle,
        parts: Vec<UploadedPart>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let meta = OpenDriveMultipartMeta::decode(&handle.upload_id)?;
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "OpenDrive complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }

        let file_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_string());

        self.with_reauth(|this| {
            let file_id = meta.file_id.clone();
            let temp_location = meta.temp_location.clone();
            let file_hash = meta.file_hash.clone();
            let file_time = file_time.clone();
            Box::pin(async move {
                this.post_form_unit(
                    "upload/close_file_upload.json",
                    &[
                        ("session_id", this.session_id.clone()),
                        ("file_id", file_id),
                        ("file_size", meta.total.to_string()),
                        ("temp_location", temp_location),
                        ("file_time", file_time),
                        ("file_hash", file_hash),
                        ("file_compressed", "0".to_string()),
                    ],
                )
                .await
            })
        })
        .await?;

        self.last_activity = std::time::Instant::now();
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        // OpenDrive does not document an explicit abort endpoint for an
        // open upload session. The closest approximation is moving the
        // partially-created file to trash, which is best-effort: any
        // failure must not mask the original transfer error.
        if let Ok(meta) = OpenDriveMultipartMeta::decode(&handle.upload_id) {
            let _ = self
                .post_form_unit(
                    "file/trash.json",
                    &[
                        ("session_id", self.session_id.clone()),
                        ("file_id", meta.file_id),
                    ],
                )
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: "https://dev.opendrive.com".into(),
            username: "u".into(),
            password: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::OpenDrive,
            "/opened",
            |path| provider.resolve_path(path).unwrap(),
        );
    }

    #[tokio::test]
    async fn opendrive_identity_uses_numeric_user_id_not_username() {
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: "dev.opendrive.com".into(),
            username: "shared@example.test".into(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        assert!(provider.sync_namespace_identity().is_none());

        provider.connected = true;
        provider.account_id = Some(101);
        let stable = serde_json::json!(["opendrive", "101"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert!(!stable.contains("shared@example.test"));

        provider.account_id = Some(202);
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        for user_id in [serde_json::json!(202), serde_json::json!("202")] {
            let login: LoginResponse = serde_json::from_value(serde_json::json!({
                "SessionID": "session",
                "UserID": user_id.clone()
            }))
            .unwrap();
            assert_eq!(login.user_id, Some(202));
            let response: UserInfoResponse = serde_json::from_value(serde_json::json!({
                "UserID": user_id,
                "UserName": "shared@example.test"
            }))
            .unwrap();
            assert_eq!(response.user_id, Some(202));
        }
        for user_id in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("not-a-number"),
            serde_json::json!(true),
        ] {
            let login: LoginResponse = serde_json::from_value(serde_json::json!({
                "SessionID": "session",
                "UserID": user_id.clone()
            }))
            .unwrap();
            assert_eq!(login.user_id, None);
        }
        let missing: LoginResponse = serde_json::from_value(serde_json::json!({
            "SessionID": "session"
        }))
        .unwrap();
        assert_eq!(missing.user_id, None);

        provider.disconnect().await.unwrap();
        assert!(provider.account_id.is_none());
        assert!(provider.account_name.is_none());
        assert!(provider.sync_namespace_identity().is_none());
    }

    #[tokio::test]
    async fn opendrive_failed_initial_path_clears_session_and_identity() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::any(|uri: axum::http::Uri| async move {
                match uri.path() {
                "/api/v1/session/login.json" => (
                    axum::http::StatusCode::OK,
                    r#"{"SessionID":"session","UserID":"202","UserName":"shared@example.test"}"#,
                )
                    .into_response(),
                "/api/v1/folder/idbypath.json" => (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "path lookup failed",
                )
                    .into_response(),
                _ => (axum::http::StatusCode::NOT_FOUND, "unexpected").into_response(),
            }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: origin,
            username: "shared@example.test".into(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: Some("/missing".into()),
            default_privacy: None,
        });

        assert!(provider.connect().await.is_err());
        server.abort();
        assert!(!provider.is_connected());
        assert!(provider.session_id.is_empty());
        assert!(provider.account_id.is_none());
        assert!(provider.account_email().is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.endpoint_identity().account.is_empty());
    }

    #[tokio::test]
    async fn opendrive_failed_reconnect_clears_identity_and_retry_uses_new_account() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(0usize));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let seen = seen.clone();
            async move {
                let mut calls = seen.lock().unwrap();
                *calls += 1;
                match *calls {
                    1 => (
                        axum::http::StatusCode::OK,
                        r#"{"SessionID":"session-a","UserID":"101","UserName":"shared@example.test"}"#,
                    ),
                    2 => (axum::http::StatusCode::UNAUTHORIZED, "expired"),
                    _ => (
                        axum::http::StatusCode::OK,
                        r#"{"SessionID":"session-b","UserID":"202","UserName":"shared@example.test"}"#,
                    ),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: origin,
            username: "shared@example.test".into(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
            default_privacy: None,
        });

        provider.connect().await.unwrap();
        assert!(provider.sync_namespace_identity().is_some());
        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.session_id.is_empty());
        assert!(provider.account_id.is_none());
        assert!(provider.account_email().is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.endpoint_identity().account.is_empty());

        provider.connect().await.unwrap();
        server.abort();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(serde_json::json!(["opendrive", "202"]).to_string().as_str())
        );
        assert_eq!(provider.session_id, "session-b");
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
    }

    /// Deep-scan 67: a `.` or `..` that a backslash split out is refused,
    /// never resolved into a path outside the name's folder.
    #[test]
    fn a_dot_segment_between_backslashes_is_refused() {
        assert!(matches!(
            super::normalize_path("/docs/a\\..\\..\\secret.txt"),
            Err(ProviderError::InvalidPath(_))
        ));
        assert!(matches!(
            super::normalize_path("/docs/..\\x"),
            Err(ProviderError::InvalidPath(_))
        ));
        assert!(matches!(
            super::normalize_path("/docs\\.\\x"),
            Err(ProviderError::InvalidPath(_))
        ));
        // A plain backslash is still a separator (pinned by the tests below).
        assert_eq!(super::normalize_path("/docs\\x").unwrap(), "/docs/x");
        assert_eq!(
            super::normalize_path("/docs/./a/../b.txt").unwrap(),
            "/docs/b.txt"
        );
    }

    #[tokio::test]
    async fn probe_contract_opendrive_settles_400_with_an_exact_parent_listing() {
        use crate::providers::upload_progress::fixture::{serve, Route};
        for (listing, expected) in [
            (r#"{"Folders":[],"Files":[]}"#, None),
            (
                r#"{"Folders":[{"FolderID":"id","Name":"target"}],"Files":[]}"#,
                Some("id"),
            ),
        ] {
            let (base, server) = serve(vec![
                Route::post(
                    "/api/v1/folder/idbypath.json",
                    400,
                    r#"{"error":{"code":400,"message":"Invalid folder path"}}"#,
                ),
                Route::get("/api/v1/folder/list.json/sid/0", 200, listing),
            ])
            .await;
            let mut p = OpenDriveProvider::new(OpenDriveConfig {
                host: base,
                username: "u".into(),
                password: SecretString::from("p".to_string()),
                initial_path: None,
                default_privacy: None,
            });
            p.connected = true;
            p.session_id = "sid".into();
            let outcome = p.folder_id_by_path("/target").await;
            server.abort();
            if let Some(id) = expected {
                assert_eq!(outcome.unwrap(), id);
            } else {
                assert!(
                    matches!(outcome, Err(ProviderError::NotFound(_))),
                    "{outcome:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn probe_contract_opendrive_preserves_file_lookup_errors() {
        use crate::providers::upload_progress::fixture::{serve, Route};
        let (base, server) = serve(vec![
            Route::post(
                "/api/v1/file/idbypath.json",
                503,
                r#"{"error":{"code":503,"message":"busy"}}"#,
            ),
            Route::get(
                "/api/v1/folder/list.json/sid/0",
                200,
                r#"{"Folders":[],"Files":[]}"#,
            ),
        ])
        .await;
        let mut p = OpenDriveProvider::new(OpenDriveConfig {
            host: base,
            username: "u".into(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        p.connected = true;
        p.session_id = "sid".into();
        let outcome = p.resolve_file_id("/target").await;
        server.abort();
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(_))),
            "{outcome:?}"
        );
    }

    /// An OpenDrive API double for `rename("/src/f.txt", "/dst/f.txt")`:
    /// `/dst` is folder `D`, holding `f.txt` only when `occupied`; the
    /// source file is `F`. Returns the provider and the form bodies of the
    /// `file/move_copy.json` calls.
    async fn provider_for_file_move(
        occupied: bool,
    ) -> (
        OpenDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_for_file_move_answering(occupied, 200, "{}").await
    }

    /// [`provider_for_file_move`] whose `file/move_copy.json` answers
    /// `move_status` and `move_body`. The download and upload endpoints of
    /// the temporary-copy fallback succeed, and the log also holds each
    /// `upload/create_file.json` form, prefixed `create_file `.
    async fn provider_for_file_move_answering(
        occupied: bool,
        move_status: u16,
        move_body: &'static str,
    ) -> (
        OpenDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let moves: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&moves);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                        .await
                        .unwrap();
                    let form: std::collections::HashMap<String, String> =
                        form_urlencoded::parse(&body).into_owned().collect();
                    let json = |status: u16, value: serde_json::Value| {
                        axum::response::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(value.to_string()))
                            .unwrap()
                    };
                    let not_found = || {
                        json(
                            404,
                            serde_json::json!({ "error": { "code": 404, "message": "not found" } }),
                        )
                    };
                    match path.as_str() {
                        "/api/v1/folder/idbypath.json" => {
                            match form.get("path").map(String::as_str) {
                                Some("/dst") | Some("dst") => {
                                    json(200, serde_json::json!({ "FolderId": "D" }))
                                }
                                _ => not_found(),
                            }
                        }
                        "/api/v1/folder/list.json/sid/D" => {
                            let files = if occupied {
                                serde_json::json!([{ "FileId": "X", "Name": "f.txt" }])
                            } else {
                                serde_json::json!([])
                            };
                            json(200, serde_json::json!({ "Folders": [], "Files": files }))
                        }
                        "/api/v1/file/idbypath.json" => {
                            json(200, serde_json::json!({ "FileId": "F" }))
                        }
                        "/api/v1/file/move_copy.json" => {
                            seen.lock()
                                .unwrap()
                                .push(String::from_utf8_lossy(&body).to_string());
                            axum::response::Response::builder()
                                .status(move_status)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(move_body))
                                .unwrap()
                        }
                        "/api/v1/download/file.json/F" => axum::response::Response::builder()
                            .status(200)
                            .body(axum::body::Body::from("abc"))
                            .unwrap(),
                        "/api/v1/upload/create_file.json" => {
                            seen.lock()
                                .unwrap()
                                .push(format!("create_file {}", String::from_utf8_lossy(&body)));
                            json(
                                200,
                                serde_json::json!({ "FileId": "N", "TempLocation": "t" }),
                            )
                        }
                        "/api/v1/upload/open_file_upload.json" => {
                            json(200, serde_json::json!({ "TempLocation": "t" }))
                        }
                        "/api/v1/upload/upload_file_chunk2.json/sid/N"
                        | "/api/v1/upload/close_file_upload.json"
                        | "/api/v1/file/trash.json" => json(200, serde_json::json!({})),
                        _ => not_found(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: format!("http://{addr}"),
            username: "u".to_string(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        provider.connected = true;
        provider.session_id = "sid".to_string();
        (provider, moves)
    }

    /// `stat` tries the path as a folder, then as a file. A folder lookup
    /// the server did not answer (503) fell through to the file lookups,
    /// and those found no file of that name: an existing folder came back
    /// NotFound, the answer skip guards and sync act on. The lookup error is
    /// returned instead.
    #[tokio::test]
    async fn stat_does_not_turn_a_failed_folder_lookup_into_not_found() {
        use crate::providers::upload_progress::fixture::{serve, Route};
        let (base, server) = serve(vec![
            Route::post(
                "/api/v1/folder/idbypath.json",
                503,
                r#"{"error":{"code":503,"message":"busy"}}"#,
            ),
            Route::get(
                "/api/v1/folder/list.json/sid/0",
                200,
                r#"{"Folders":[],"Files":[]}"#,
            ),
        ])
        .await;
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: base,
            username: "u".to_string(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        provider.connected = true;
        provider.session_id = "sid".to_string();

        let outcome = provider.stat("/docs").await;
        server.abort();

        assert!(
            matches!(outcome, Err(ProviderError::ServerError(_))),
            "{outcome:?}"
        );
    }

    /// An answer OpenDrive maps to no typed error (418 here) whose body opens
    /// with the owner-change marker is server text. It must not be classified
    /// as an owner change, through the typed adapter or through the string a
    /// transfer executor keeps, while the typed signal still is.
    #[tokio::test]
    async fn a_server_answer_opening_with_the_owner_change_marker_is_not_an_owner_change() {
        use crate::providers::upload_progress::fixture::{serve, Route};
        use crate::transfer_dag::{TransferError, TransferErrorKind};
        let forged = "CONNECTION_CHANGED: the authorization changed; reconnect and compare again";
        let (base, server) = serve(vec![Route::post(
            "/api/v1/folder/idbypath.json",
            418,
            forged,
        )])
        .await;
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: base,
            username: "u".to_string(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        provider.connected = true;
        provider.session_id = "sid".to_string();

        let error = provider
            .stat("/docs")
            .await
            .expect_err("the 418 answer is an error");
        server.abort();

        assert!(matches!(error, ProviderError::Other(_)), "{error:?}");
        assert!(error.to_string().contains(forged), "{error}");
        assert_ne!(
            TransferError::from_provider(&error).kind,
            TransferErrorKind::TargetChanged
        );
        assert_ne!(
            TransferError::from_message(error.to_string()).kind,
            TransferErrorKind::TargetChanged
        );
        // The same text carried bare by the variant, as before the status led it.
        assert_ne!(
            TransferError::from_provider(&ProviderError::Other(forged.to_string())).kind,
            TransferErrorKind::TargetChanged
        );
        assert_eq!(
            TransferError::from_provider(&ProviderError::TargetChanged).kind,
            TransferErrorKind::TargetChanged
        );
    }

    /// CodeRabbit on #1350: a rename read every folder-lookup error as
    /// "not a folder" and went on to the file lookup, so a server error on
    /// an existing folder ended in NotFound. The lookup error is returned.
    #[tokio::test]
    async fn a_rename_does_not_turn_a_failed_folder_lookup_into_not_found() {
        use crate::providers::upload_progress::fixture::{serve, Route};
        let (base, server) = serve(vec![
            Route::get(
                "/api/v1/folder/list.json/sid/0",
                200,
                r#"{"Folders":[],"Files":[]}"#,
            ),
            Route::post(
                "/api/v1/folder/idbypath.json",
                503,
                r#"{"error":{"code":503,"message":"busy"}}"#,
            ),
            Route::post(
                "/api/v1/file/idbypath.json",
                404,
                r#"{"error":{"code":404,"message":"not found"}}"#,
            ),
        ])
        .await;
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: base,
            username: "u".to_string(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        provider.connected = true;
        provider.session_id = "sid".to_string();

        let outcome = provider.rename("/docs", "/docs2").await;
        server.abort();

        assert!(
            matches!(outcome, Err(ProviderError::ServerError(_))),
            "{outcome:?}"
        );
    }

    /// Upload a 300 KB file of incompressible bytes through the OpenDrive
    /// upload flow to a local double whose chunk upload answers
    /// `chunk_status`, asking for compression when `compress`; returns the
    /// outcome and the progress updates.
    async fn upload_flow_against_fixture(
        chunk_status: u16,
        compress: bool,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, Route};
        let opened = format!(r#"{{"TempLocation":"t","RequireCompression":{compress}}}"#);
        let (base, server) = serve(vec![
            Route::post(
                "/api/v1/upload/create_file.json",
                200,
                r#"{"FileId":"N","TempLocation":"t"}"#,
            ),
            Route::post("/api/v1/upload/open_file_upload.json", 200, opened),
            Route::post(
                "/api/v1/upload/upload_file_chunk2.json/sid/N",
                chunk_status,
                "{}",
            ),
            Route::post("/api/v1/upload/close_file_upload.json", 200, "{}"),
        ])
        .await;
        let mut provider = OpenDriveProvider::new(OpenDriveConfig {
            host: base,
            username: "u".to_string(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        provider.connected = true;
        provider.session_id = "sid".to_string();
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut state = 0x2545_f491_u32;
        let noise: Vec<u8> = (0..300 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        std::fs::write(file.path(), noise).unwrap();
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// #368: the chunk upload carries the whole file and reported nothing
    /// until the upload was closed. The bar now follows the bytes going out,
    /// compressed or not, counted against the file, and reaches 100 only once
    /// the upload is closed.
    #[tokio::test]
    async fn upload_reports_real_progress_compressed_or_not() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        for compress in [false, true] {
            let (outcome, updates) = upload_flow_against_fixture(200, compress).await;
            assert!(outcome.is_ok(), "compress={compress}: {outcome:?}");
            assert_eq!(
                updates.first(),
                Some(&(0, 300 * 1024)),
                "the bar opens at 0"
            );
            assert_real_progress(&updates, 300 * 1024, true);

            let (outcome, updates) = upload_flow_against_fixture(500, compress).await;
            assert!(outcome.is_err(), "compress={compress}");
            assert_real_progress(&updates, 300 * 1024, false);
        }
    }

    #[tokio::test]
    async fn file_move_never_asks_the_server_to_overwrite() {
        let (mut provider, moves) = provider_for_file_move(false).await;
        provider
            .rename("/src/f.txt", "/dst/f.txt")
            .await
            .expect("move");
        let moves = moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert!(moves[0].contains("overwrite_if_exists=false"), "{moves:?}");
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`, the AeroCrypt marker publish), and the trait default
    /// forwards it to `rename`, which refuses an occupied destination.
    #[tokio::test]
    async fn replace_moves_over_an_existing_destination_with_overwrite() {
        let (mut provider, moves) = provider_for_file_move(true).await;
        provider
            .replace("/src/f.txt", "/dst/f.txt")
            .await
            .expect("replace");
        let moves = moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert!(moves[0].contains("src_file_id=F"), "{moves:?}");
        assert!(moves[0].contains("overwrite_if_exists=true"), "{moves:?}");
    }

    /// A name taken between the destination check and the move: OpenDrive
    /// refuses it with a client error, which reached the caller as
    /// InvalidPath instead of AlreadyExists.
    #[tokio::test]
    async fn a_move_refused_for_a_taken_name_is_already_exists() {
        let (mut provider, _) = provider_for_file_move_answering(
            false,
            400,
            r#"{"error":{"code":409,"message":"File with the same name already exists"}}"#,
        )
        .await;
        let outcome = provider.rename("/src/f.txt", "/dst/f.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
    }

    /// On an account whose move_copy refuses `move`, a rename downloads and
    /// uploads the file. The destination was checked free first; the upload
    /// asked the server to write over any file there anyway
    /// (`open_if_exists=1`), so one that appeared since was overwritten. A
    /// rename now asks for a refusal; a replace still overwrites.
    #[tokio::test]
    async fn the_temporary_copy_fallback_overwrites_only_for_a_replace() {
        for (overwrite, expected) in [(false, "open_if_exists=0"), (true, "open_if_exists=1")] {
            let (mut provider, log) = provider_for_file_move_answering(
                false,
                400,
                r#"{"error":{"code":400,"message":"Invalid value specified for `move`"}}"#,
            )
            .await;
            let outcome = if overwrite {
                provider.replace("/src/f.txt", "/dst/f.txt").await
            } else {
                provider.rename("/src/f.txt", "/dst/f.txt").await
            };
            outcome.expect("the fallback moves the file");
            let log = log.lock().unwrap().clone();
            let created: Vec<&String> = log
                .iter()
                .filter(|e| e.starts_with("create_file "))
                .collect();
            assert_eq!(created.len(), 1, "{log:?}");
            assert!(created[0].contains(expected), "{overwrite}: {created:?}");
        }
    }

    /// Every caller that needs atomicity stages its temporary next to the
    /// target, and in one folder OpenDrive only renames (`file/rename.json`),
    /// which refuses a taken name with 409: the edit uploaded its temporary
    /// and then failed (found live on 2026-09-26). The answer is no, so those
    /// callers refuse before writing anything.
    #[tokio::test]
    async fn opendrive_does_not_claim_an_atomic_replace() {
        let (mut provider, _) = provider_for_file_move(false).await;
        assert!(!provider.supports_atomic_replace().await.unwrap());
        assert!(!provider.replace_sets_aside());
    }

    #[tokio::test]
    async fn file_move_refuses_an_existing_destination_before_moving() {
        let (mut provider, moves) = provider_for_file_move(true).await;
        let outcome = provider.rename("/src/f.txt", "/dst/f.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(moves.lock().unwrap().is_empty());
    }

    use serde_json::json;

    #[test]
    fn normalize_api_host_corrects_webdav_and_bare_domain() {
        // The footgun (#368): a preset-less mode switch from OpenDrive WebDAV
        // leaves the WebDAV frontend host, so the API call hits the HTML auth
        // page. These must all snap to the API host.
        assert_eq!(normalize_opendrive_api_host(""), "dev.opendrive.com");
        assert_eq!(
            normalize_opendrive_api_host("webdav.opendrive.com"),
            "dev.opendrive.com"
        );
        assert_eq!(
            normalize_opendrive_api_host("https://webdav.opendrive.com/"),
            "dev.opendrive.com"
        );
        assert_eq!(
            normalize_opendrive_api_host("WEBDAV.OpenDrive.com"),
            "dev.opendrive.com"
        );
        assert_eq!(
            normalize_opendrive_api_host("opendrive.com"),
            "dev.opendrive.com"
        );
    }

    #[test]
    fn normalize_api_host_passes_through_valid_and_custom_hosts() {
        // The correct API host and any deliberate custom endpoint are untouched
        // (only surrounding whitespace is trimmed).
        assert_eq!(
            normalize_opendrive_api_host("dev.opendrive.com"),
            "dev.opendrive.com"
        );
        assert_eq!(
            normalize_opendrive_api_host("  dev.opendrive.com  "),
            "dev.opendrive.com"
        );
        assert_eq!(
            normalize_opendrive_api_host("https://my-proxy.example.com"),
            "https://my-proxy.example.com"
        );
    }

    #[test]
    fn parse_u64_value_accepts_number_string_bool_and_null() {
        assert_eq!(parse_u64_value(Some(&json!(42))), 42);
        assert_eq!(parse_u64_value(Some(&json!("123"))), 123);
        assert_eq!(parse_u64_value(Some(&json!("not-a-number"))), 0);
        assert_eq!(parse_u64_value(Some(&json!(true))), 1);
        assert_eq!(parse_u64_value(Some(&json!(false))), 0);
        assert_eq!(parse_u64_value(None), 0);
        assert_eq!(parse_u64_value(Some(&json!(null))), 0);
    }

    #[test]
    fn message_is_file_size_limit_detects_hard_per_file_cap() {
        // The exact OpenDrive free/Basic 403 body (live-tested 2026-06-21).
        assert!(OpenDriveProvider::message_is_file_size_limit(
            "File size limit exceeded. Maximum allowed file size: 100 MB"
        ));
        // A plain authorization 403 must stay PermissionDenied.
        assert!(!OpenDriveProvider::message_is_file_size_limit("Forbidden"));
        assert!(!OpenDriveProvider::message_is_file_size_limit(
            "Access denied"
        ));
    }

    #[test]
    fn access_to_permissions_maps_known_levels() {
        // Mapping confirmed against `test_set_folder_access.php` and
        // `test_set_file_access.php` shipped with the OpenDrive API guide:
        // 0 = private, 1 = public, 2 = hidden.
        assert_eq!(access_to_permissions(0), Some("private"));
        assert_eq!(access_to_permissions(1), Some("public"));
        assert_eq!(access_to_permissions(2), Some("hidden"));
        assert_eq!(access_to_permissions(3), None);
        assert_eq!(access_to_permissions(99), None);
    }

    #[test]
    fn opendrive_access_level_round_trips_via_api_value() {
        // The api_value strings must keep the same mapping as the
        // listing-side Access integer, otherwise a set_*_access call
        // would write a value the next listing pass would misread.
        assert_eq!(OpenDriveAccessLevel::Private.to_api_value(), "0");
        assert_eq!(OpenDriveAccessLevel::Public.to_api_value(), "1");
        assert_eq!(OpenDriveAccessLevel::Hidden.to_api_value(), "2");

        for level in [
            OpenDriveAccessLevel::Private,
            OpenDriveAccessLevel::Public,
            OpenDriveAccessLevel::Hidden,
        ] {
            let raw: u64 = level.to_api_value().parse().unwrap();
            let token = access_to_permissions(raw).unwrap();
            let expected = match level {
                OpenDriveAccessLevel::Private => "private",
                OpenDriveAccessLevel::Public => "public",
                OpenDriveAccessLevel::Hidden => "hidden",
            };
            assert_eq!(token, expected, "level={:?}", level);
        }
    }

    #[test]
    fn parse_boolish_accepts_bool_number_and_textual_variants() {
        assert!(parse_boolish(Some(&json!(true))));
        assert!(!parse_boolish(Some(&json!(false))));
        assert!(parse_boolish(Some(&json!(1))));
        assert!(!parse_boolish(Some(&json!(0))));
        assert!(parse_boolish(Some(&json!("yes"))));
        assert!(parse_boolish(Some(&json!("On"))));
        assert!(parse_boolish(Some(&json!("TRUE"))));
        assert!(!parse_boolish(Some(&json!("no"))));
        assert!(!parse_boolish(None));
    }

    #[test]
    fn parse_timestamp_rejects_non_positive_and_accepts_ms() {
        assert_eq!(parse_timestamp_to_iso(Some(&json!(0))), None);
        assert_eq!(parse_timestamp_to_iso(Some(&json!(-1))), None);
        assert_eq!(parse_timestamp_to_iso(None), None);
        let secs = parse_timestamp_to_iso(Some(&json!(1_700_000_000))).unwrap();
        assert!(secs.starts_with("2023-"));
        // values > 10 digits are treated as milliseconds
        let ms = parse_timestamp_to_iso(Some(&json!(1_700_000_000_000_i64))).unwrap();
        assert!(ms.starts_with("2023-"));
    }

    #[test]
    fn normalize_path_rejects_null_bytes() {
        let err = normalize_path("evil\0path").unwrap_err();
        assert!(matches!(err, ProviderError::InvalidPath(_)));
    }

    #[test]
    fn normalize_path_resolves_dotdot_and_backslashes() {
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(normalize_path("").unwrap(), "/");
        assert_eq!(normalize_path("/a/b/c").unwrap(), "/a/b/c");
        assert_eq!(normalize_path("a/b/../c").unwrap(), "/a/c");
        assert_eq!(normalize_path("/a/./b").unwrap(), "/a/b");
        assert_eq!(normalize_path(r"a\b\c").unwrap(), "/a/b/c");
        assert_eq!(normalize_path("/a/b/../../..").unwrap(), "/");
    }

    #[test]
    fn a_leading_backslash_is_the_root_and_a_relative_path_joins_the_current_folder() {
        let mut p = OpenDriveProvider::new(OpenDriveConfig {
            host: "https://dev.opendrive.com".into(),
            username: "u".into(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        });
        p.current_path = "/Cloud".to_string();
        assert_eq!(p.resolve_path("\\docs\\a ").unwrap(), "/docs/a ");
        assert_eq!(p.resolve_path("/docs").unwrap(), "/docs");
        assert_eq!(p.resolve_path("sub\\a").unwrap(), "/Cloud/sub/a");
    }

    #[test]
    fn split_parent_child_handles_root_and_nested() {
        assert_eq!(split_parent_child("/"), ("/".to_string(), String::new()));
        assert_eq!(split_parent_child(""), ("/".to_string(), String::new()));
        assert_eq!(
            split_parent_child("/file.txt"),
            ("/".to_string(), "file.txt".to_string())
        );
        assert_eq!(
            split_parent_child("/a/b/file.txt"),
            ("/a/b".to_string(), "file.txt".to_string())
        );
    }

    // ---- S3-T04 multipart trait wiring ----

    #[test]
    fn opendrive_multipart_meta_roundtrip_preserves_fields() {
        let meta = OpenDriveMultipartMeta {
            file_id: "12345-XYZ".to_string(),
            temp_location: "https://upload.opendrive.com/tmp/abc123".to_string(),
            file_hash: "d41d8cd98f00b204e9800998ecf8427e".to_string(),
            name: "weird name (1).bin".to_string(),
            total: 1_073_741_824,
            part: 5 * 1024 * 1024,
        };
        let encoded = meta.encode();
        let decoded = OpenDriveMultipartMeta::decode(&encoded).expect("decode roundtrip");
        assert_eq!(meta, decoded);
    }

    #[test]
    fn opendrive_multipart_meta_decode_rejects_garbage() {
        let err = OpenDriveMultipartMeta::decode("{not json}").unwrap_err();
        assert!(matches!(err, ProviderError::Other(_)));
    }

    #[test]
    fn opendrive_runner_part_size_clamps_and_never_returns_zero() {
        assert_eq!(opendrive_runner_part_size(1024), 1024);
        assert_eq!(
            opendrive_runner_part_size(OPENDRIVE_MULTIPART_PART_SIZE),
            OPENDRIVE_MULTIPART_PART_SIZE
        );
        assert_eq!(
            opendrive_runner_part_size(50 * 1024 * 1024 * 1024),
            OPENDRIVE_MULTIPART_PART_SIZE
        );
        assert_eq!(opendrive_runner_part_size(0), 1);
    }

    #[test]
    fn opendrive_chunk_offset_math_matches_runner_formula() {
        let part = OPENDRIVE_MULTIPART_PART_SIZE;
        // part_number is 1-based, so offset = (n-1)*part.
        let off = |n: u32| -> u64 { (n as u64 - 1) * part };
        assert_eq!(off(1), 0);
        assert_eq!(off(2), part);
        assert_eq!(off(3), 2 * part);
        // last chunk ends at total (no zero-byte tail allowed)
        let total: u64 = 2 * part + 1024;
        let last = 3u32; // ceil(total / part)
        let last_offset = off(last);
        assert_eq!(last_offset, 2 * part);
        let last_len = (total - last_offset) as usize;
        assert_eq!(last_len, 1024);
    }

    #[test]
    fn opendrive_transfer_hints_advertise_multipart_with_md5() {
        // Constructing a real provider needs an authenticated session;
        // the hints are static so we can exercise them via a stub.
        let cfg = OpenDriveConfig {
            host: "dev.opendrive.com".to_string(),
            username: "u".to_string(),
            password: SecretString::from("p".to_string()),
            initial_path: None,
            default_privacy: None,
        };
        let p = OpenDriveProvider::new(cfg);
        let hints = p.transfer_optimization_hints();
        assert!(hints.supports_multipart);
        assert_eq!(hints.multipart_threshold, OPENDRIVE_MULTIPART_THRESHOLD);
        assert_eq!(hints.multipart_part_size, OPENDRIVE_MULTIPART_PART_SIZE);
        // #368: OpenDrive's chunk protocol is strictly sequential, so parts must
        // be sent one at a time (fan-out 1), not in parallel.
        assert_eq!(hints.multipart_max_parallel, 1);
        assert!(hints.supports_resume_download);
        assert!(hints.supports_resume_upload);
        assert!(hints.supports_server_checksum);
        assert_eq!(hints.preferred_checksum_algo.as_deref(), Some("md5"));
    }
}
