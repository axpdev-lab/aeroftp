//! Box Cloud Storage Provider
//!
//! Implements StorageProvider for Box using the Box API v2.
//! Uses OAuth2 PKCE for authentication.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use chrono;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use std::collections::HashMap;
use tracing::info;

use super::types::BoxConfig;
use super::{
    oauth2::{OAuth2Manager, OAuthConfig},
    sanitize_api_error, FileVersion, MultipartHandle, ProviderError, ProviderTransferExecutorKind,
    ProviderType, RemoteEntry, ShareLinkCapabilities, ShareLinkInfo, ShareLinkOptions,
    ShareLinkResult, StorageInfo, StorageProvider, UploadedPart,
};

/// Box API endpoints
const API_BASE: &str = "https://api.box.com/2.0";

/// Box requires multipart upload sessions for files >= 20 MiB. Below this the
/// simple `/files/content` POST is faster. The trait runner uses the same
/// threshold so single-PUT files keep the legacy path.
const BOX_SESSION_THRESHOLD: u64 = 20 * 1024 * 1024;

/// How long the best-effort deletion of an abandoned upload session may take.
const BOX_ABORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Honest file/session ceiling for chunked-upload part workers (DAG-P1-05B).
/// Matches `multipart_max_parallel` and the AIMD default.
const BOX_TRANSFER_MAX_SESSIONS: u16 = 4;

/// Advertised planning part size; the live session must return the same value
/// or begin fails closed (no runner re-shaping yet).
const BOX_ADVERTISED_PART_SIZE: u64 = 8 * 1024 * 1024;

/// Opaque metadata threaded through `MultipartHandle.upload_id` for the Box
/// chunked-upload-v2 trait. Box is unusual in two ways:
///
/// - The server picks the `part_size` (returned by
///   `POST /files/upload_sessions`), so we cannot derive it from the
///   advertised hint — we MUST round-trip the server value.
/// - The `commit` call needs every part's `{part_id, offset, size, sha1}`
///   receipt plus a whole-file SHA-1 `Digest` header.
///
/// Storing the per-part receipts on the handle would balloon it, so the
/// trait method shape pushes them through `UploadedPart.etag` (encoded as
/// JSON, since Box's receipt is more than just an ETag) and rebuilds the
/// commit list at `complete_multipart_upload` time. The whole-file SHA-1
/// is recomputed from disk to keep `upload_part` stateless.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
struct BoxMultipartMeta {
    session_id: String,
    upload_part_url: String,
    commit_url: String,
    total: u64,
    part: u64,
    local_path: String,
}

impl BoxMultipartMeta {
    fn encode(&self) -> String {
        serde_json::to_string(self).expect("BoxMultipartMeta is always serializable")
    }

    fn decode(s: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(s)
            .map_err(|e| ProviderError::Other(format!("Invalid Box multipart handle: {}", e)))
    }
}

/// Per-part receipt embedded inside `UploadedPart.etag` so
/// `complete_multipart_upload` can reconstruct the Box commit body. Box's
/// `part` JSON object has the shape `{part_id, offset, size, sha1}`.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
struct BoxPartReceipt {
    part_id: String,
    offset: u64,
    size: u64,
    sha1: String,
}

/// T-DEBT-05 S1-T02e: Box returns 429 with a standard `Retry-After` header
/// (seconds form). Box does not use a JSON body field for the hint; the
/// header is the authoritative source. Box may also return 503 in
/// maintenance windows, which is congestion the same way OneDrive's 503
/// is.
fn box_is_rate_limited(status: u16) -> bool {
    status == 429 || status == 503
}

/// How many times a commit answered 202 Accepted is sent again, and how
/// long the whole wait may last, before the upload is reported as failed.
const BOX_COMMIT_MAX_ATTEMPTS: u32 = 30;
const BOX_COMMIT_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(300);
/// The wait between two commits when a 202 carries no usable Retry-After,
/// and the most a single Retry-After is honoured for.
const BOX_COMMIT_DEFAULT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
const BOX_COMMIT_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// Compute the marker substring for a Box rate-limit response. Pure-fn
/// so the test exercises the header-parsing branches without any HTTP
/// scaffolding.
fn box_retry_marker_tail(status: u16, retry_header: Option<&str>) -> Option<String> {
    if !box_is_rate_limited(status) {
        return None;
    }
    let hint = super::retry_after::parse_retry_after_seconds(retry_header.unwrap_or(""))?;
    Some(crate::transfer_dag::adaptive::embed_retry_after_marker(
        hint.as_secs(),
    ))
}

impl BoxProvider {
    /// The file `file_id` as `GET /files/{id}` answers it, named for `path`.
    async fn file_entry_of_id(
        &mut self,
        file_id: &str,
        path: &str,
    ) -> Result<RemoteEntry, ProviderError> {
        let token = self.get_token().await?;
        let resp = self
            .client
            .get(format!(
                "{}/files/{}?fields=name,type,size,modified_at",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        let resp = box_lookup_response(resp, path).await?;
        let text = super::version_listing_text(resp).await?;
        let item: BoxItem = serde_json::from_str(&text)
            .map_err(|e| ProviderError::ParseError(super::json_parse_error(&e)))?;
        let mut entry = RemoteEntry::directory(
            crate::restricted_chars::decode_leaf(ProviderType::Box, &item.name),
            Self::normalize_path(path),
        );
        entry.is_dir = false;
        entry.size = item.size.unwrap_or(0);
        entry.modified = item.modified_at;
        Ok(entry)
    }

    /// The id of the current version of file `file_id` (`file_version.id`),
    /// read up to the listing cap.
    async fn current_version_of_id(
        &mut self,
        file_id: &str,
        path: &str,
    ) -> Result<Option<String>, ProviderError> {
        let token = self.get_token().await?;
        let resp = self
            .client
            .get(format!(
                "{}/files/{}?fields=file_version",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))?;
        let resp = box_lookup_response(resp, path).await?;
        let text = super::version_listing_text(resp).await?;
        let item: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| ProviderError::ParseError(super::json_parse_error(&e)))?;
        Ok(item
            .get("file_version")
            .and_then(|v| v.get("id"))
            .and_then(|id| id.as_str())
            .map(str::to_string))
    }
}

/// Build a `ProviderError::Other` from a failed Box HTTP response,
/// appending the Retry-After marker when the response is a throttle
/// signal. The `context_prefix` is prepended verbatim.
async fn box_error_from_response(
    response: reqwest::Response,
    context_prefix: &str,
) -> ProviderError {
    let status = response.status();
    let retry_header = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let text = response.text().await.unwrap_or_default();
    let mut msg = format!(
        "{} {}: {}",
        context_prefix,
        status,
        sanitize_api_error(&text)
    );
    if let Some(tail) = box_retry_marker_tail(status.as_u16(), retry_header.as_deref()) {
        msg.push_str(&tail);
    }
    ProviderError::Other(msg)
}
/// A refusal shown by its status, Box's error `code` and the `reason` and
/// parameter `name` of each entry of `context_info.errors`, each only when
/// it is one Box documents or one sent here; never Box's free text. An
/// answer about a file's shared link can carry a link's URL (the one asked
/// about, its `download_url` or `vanity_url`, or one another client set
/// meanwhile), which opens the file while the link lives, and Box repeats a
/// refused password in its `message`.
async fn box_link_status_error(response: reqwest::Response, context_prefix: &str) -> ProviderError {
    // Box's documented client error codes: a code is shown only when it is
    // one of them. Its shape says nothing of what it holds, and a refusal
    // could carry a lowercase secret in that field.
    const KNOWN: &[&str] = &[
        "access_denied",
        "access_denied_insufficient_permissions",
        "access_denied_item_locked",
        "access_from_location_blocked",
        "bad_request",
        "conflict",
        "forbidden",
        "insufficient_scope",
        "item_name_invalid",
        "method_not_allowed",
        "not_found",
        "precondition_failed",
        "rate_limit_exceeded",
        "unauthorized",
    ];
    // Box's documented `context_info.errors[].reason` values for a request it
    // refuses, and the parameters a shared-link request sends.
    const KNOWN_REASONS: &[&str] = &["invalid_parameter", "missing_parameter"];
    const SENT_NAMES: &[&str] = &[
        "access",
        "can_download",
        "can_edit",
        "password",
        "permissions",
        "shared_link",
        "unshared_at",
    ];
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let reply = serde_json::from_str::<serde_json::Value>(&text).ok();
    let known = |value: Option<&serde_json::Value>, list: &[&'static str]| {
        let value = value?.as_str()?;
        list.iter().find(|known| **known == value).copied()
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(code) = known(reply.as_ref().and_then(|r| r.get("code")), KNOWN) {
        parts.push(code.to_string());
    }
    let errors = reply
        .as_ref()
        .and_then(|r| r.pointer("/context_info/errors"))
        .and_then(|errors| errors.as_array());
    for error in errors.into_iter().flatten() {
        let Some(reason) = known(error.get("reason"), KNOWN_REASONS) else {
            continue;
        };
        let part = match known(error.get("name"), SENT_NAMES) {
            Some(name) => format!("{reason}: {name}"),
            None => reason.to_string(),
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    let shown = if parts.is_empty() {
        format!("{context_prefix} {status}")
    } else {
        format!("{context_prefix} {status} ({})", parts.join(", "))
    };
    match status.as_u16() {
        401 => ProviderError::AuthenticationFailed(shown),
        403 => ProviderError::PermissionDenied(shown),
        404 => ProviderError::NotFound(shown),
        _ => ProviderError::Other(shown),
    }
}

/// A lookup is absent only on the endpoint's explicit 404 answer.
async fn box_lookup_response(
    response: reqwest::Response,
    path: &str,
) -> Result<reqwest::Response, ProviderError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(ProviderError::NotFound(path.to_string()));
    }
    let error = box_error_from_response(response, "Box lookup failed:").await;
    Err(match status.as_u16() {
        401 => ProviderError::AuthenticationFailed(error.to_string()),
        403 => ProviderError::PermissionDenied(error.to_string()),
        _ => error,
    })
}

const UPLOAD_BASE: &str = "https://upload.box.com/api/2.0";

/// Box watermark info (returned by fields=watermark_info)
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxWatermarkInfo {
    is_watermarked: Option<bool>,
}

/// Box folder item
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxItem {
    #[serde(rename = "type")]
    item_type: String,
    id: String,
    name: String,
    size: Option<u64>,
    modified_at: Option<String>,
    created_at: Option<String>,
    watermark_info: Option<BoxWatermarkInfo>,
    #[serde(default)]
    tags: Vec<String>,
    /// Server-computed SHA-1 (Box returns it on file objects when
    /// requested via `fields=sha1`). Absent for folders.
    #[serde(default)]
    sha1: Option<String>,
}

/// Box folder items response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxItemCollection {
    entries: Vec<BoxItem>,
    total_count: u64,
    #[allow(dead_code)]
    offset: u64,
    #[allow(dead_code)]
    limit: u64,
}

/// Box user info (for quota)
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxUser {
    space_amount: u64,
    space_used: u64,
}

/// Box shared link response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxSharedLink {
    url: String,
    #[serde(default)]
    effective_access: Option<String>,
    /// `can_edit`, `can_download` or `can_preview`: what a recipient can do.
    #[serde(default)]
    effective_permission: Option<String>,
    #[serde(default)]
    unshared_at: Option<String>,
    #[serde(default)]
    is_password_enabled: Option<bool>,
}

/// Box file/folder with shared link
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxItemWithLink {
    shared_link: Option<BoxSharedLink>,
    #[serde(default)]
    etag: Option<String>,
}

/// Box file version entry
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxFileVersion {
    id: String,
    #[serde(rename = "type")]
    version_type: String,
    size: Option<u64>,
    modified_at: Option<String>,
    modified_by: Option<BoxVersionUser>,
}

/// Box version user
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxVersionUser {
    name: Option<String>,
}

/// Box versions collection: one page of `total_count` versions.
#[derive(Debug, Deserialize)]
struct BoxVersionCollection {
    entries: Vec<BoxFileVersion>,
    #[serde(default)]
    total_count: Option<u64>,
    /// The slot this page starts at, and how many slots it covers: Box
    /// pages by slot, and a page can hold fewer versions than its `limit`.
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

/// A `GET /files/:id/versions` answer in the order every `list_versions`
/// answers in ([`super::versions_current_first`]): Box lists only the past
/// versions, so the file as it is now becomes row 0.
/// Past version ids are Box's own, one per version of every file; the current
/// row is bound to the file id it was listed from
/// ([`super::bind_version_to_file`]), so its download refuses another file
/// that took the path since.
/// `current` is the `file_version.id` the file had when it was listed: the
/// current row then carries it ([`super::bound_current_row`]), so its
/// download reads the file only while that version is still current.
fn versions_in_dialog_order(
    versions: BoxVersionCollection,
    file: &RemoteEntry,
    file_id: &str,
    current: Option<&str>,
) -> Vec<FileVersion> {
    let mut rows = super::versions_after_the_file(
        versions
            .entries
            .into_iter()
            .map(|v| FileVersion {
                id: v.id,
                modified: v.modified_at,
                size: v.size.unwrap_or(0),
                modified_by: v.modified_by.and_then(|u| u.name),
                deleted: false,
            })
            .collect(),
        file,
    );
    for row in rows
        .iter_mut()
        .filter(|row| row.id == super::CURRENT_VERSION_ID)
    {
        row.id = match current {
            Some(version) => super::bound_current_row(file_id, version),
            None => super::bind_version_to_file(file_id, super::CURRENT_VERSION_ID),
        };
    }
    rows
}

/// The listed current row of `file_id` (`<file id>:current`): `Some(true)`
/// when it was listed from that file, `Some(false)` when from another one,
/// `None` for any other version id.
fn box_current_row_of(version_id: &str, file_id: &str) -> Option<bool> {
    match version_id.split_once(':') {
        Some((listed, super::CURRENT_VERSION_ID)) => Some(listed == file_id),
        _ => None,
    }
}

/// Box trash item (includes trashed_at)
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxTrashItem {
    #[serde(rename = "type")]
    item_type: String,
    id: String,
    name: String,
    size: Option<u64>,
    modified_at: Option<String>,
    trashed_at: Option<String>,
    /// The folder the item was trashed from.
    #[serde(default)]
    parent: Option<BoxFolderRef>,
}

/// A folder named by its id, as Box nests it in an item (`parent`).
#[derive(Debug, Deserialize)]
struct BoxFolderRef {
    id: String,
}

/// Box trash items collection
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxTrashCollection {
    entries: Vec<BoxTrashItem>,
    total_count: u64,
    offset: u64,
    limit: u64,
}

/// Box comment
#[derive(Debug, Deserialize, serde::Serialize)]
pub struct BoxComment {
    id: String,
    message: Option<String>,
    created_at: Option<String>,
    created_by: Option<BoxCommentUser>,
}

/// Box comment user
#[derive(Debug, Deserialize, serde::Serialize)]
pub struct BoxCommentUser {
    name: Option<String>,
    login: Option<String>,
}

/// Box comment collection
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxCommentCollection {
    entries: Vec<BoxComment>,
}

/// Box collaboration
#[derive(Debug, Deserialize, serde::Serialize)]
pub struct BoxCollaboration {
    id: String,
    role: Option<String>,
    status: Option<String>,
    accessible_by: Option<BoxCollabUser>,
    created_at: Option<String>,
}

/// Box collaboration user
#[derive(Debug, Deserialize, serde::Serialize)]
pub struct BoxCollabUser {
    #[serde(rename = "type")]
    user_type: Option<String>,
    id: Option<String>,
    name: Option<String>,
    login: Option<String>,
}

/// Box collaboration collection
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxCollabCollection {
    entries: Vec<BoxCollaboration>,
}

/// Box folder lock
#[derive(Debug, Deserialize, serde::Serialize)]
pub struct BoxFolderLock {
    id: String,
}

/// Box folder lock collection
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BoxFolderLockCollection {
    entries: Vec<BoxFolderLock>,
}

/// Box Storage Provider
pub struct BoxProvider {
    config: BoxConfig,
    oauth_manager: OAuth2Manager,
    client: reqwest::Client,
    connected: bool,
    current_path: String,
    current_folder_id: String,
    /// Cache: path -> folder ID
    id_cache: HashMap<String, String>,
    /// Authenticated user email
    account_email: Option<String>,
    account_id: Option<String>,
    /// Server profile identifier owning these OAuth tokens. Empty when the
    /// caller has not bound a profile (legacy singleton key path). Issue #214.
    profile_id: String,
    /// Test-only upload API base. `None` keeps production `UPLOAD_BASE`.
    #[cfg(test)]
    upload_base_override: Option<String>,
    /// Test-only API base. `None` keeps production `API_BASE`.
    #[cfg(test)]
    api_base_override: Option<String>,
    /// Test-only bearer token for local HTTP fixtures (bypasses vault).
    #[cfg(test)]
    test_access_token: Option<String>,
}

impl BoxProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: BoxConfig) -> Self {
        Self {
            config,
            oauth_manager: OAuth2Manager::new(),
            client: reqwest::Client::builder()
                .user_agent(crate::providers::AEROFTP_USER_AGENT)
                .connect_timeout(crate::providers::http_limits::limit(
                    std::time::Duration::from_secs(30),
                ))
                .read_timeout(crate::providers::http_limits::limit(
                    crate::providers::http_limits::READ_TIMEOUT,
                ))
                .build()
                .unwrap_or_default(),
            connected: false,
            current_path: "/".to_string(),
            current_folder_id: "0".to_string(),
            account_email: None,
            account_id: None,
            id_cache: {
                let mut m = HashMap::new();
                m.insert("/".to_string(), "0".to_string());
                m
            },
            profile_id: String::new(),
            #[cfg(test)]
            upload_base_override: None,
            #[cfg(test)]
            api_base_override: None,
            #[cfg(test)]
            test_access_token: None,
        }
    }

    /// Connected worker for unit tests (no network). Production clones use
    /// [`StorageProvider::clone_for_transfer`] after a real `connect`.
    #[cfg(test)]
    fn connected_for_test(config: BoxConfig) -> Self {
        let mut p = Self::new(config);
        p.connected = true;
        p
    }

    /// Bound transfer-worker clone: shares OAuth manager + HTTP client, seeds
    /// only root plus the current path/folder mapping (never copies the full
    /// unbounded `id_cache`).
    fn clone_transfer_worker(&self) -> Self {
        let mut id_cache = HashMap::new();
        id_cache.insert("/".to_string(), "0".to_string());
        if self.current_path != "/" && !self.current_folder_id.is_empty() {
            id_cache.insert(self.current_path.clone(), self.current_folder_id.clone());
        }
        Self {
            config: self.config.clone(),
            oauth_manager: self.oauth_manager.clone(),
            client: self.client.clone(),
            connected: self.connected,
            current_path: self.current_path.clone(),
            current_folder_id: self.current_folder_id.clone(),
            id_cache,
            account_email: self.account_email.clone(),
            account_id: self.account_id.clone(),
            profile_id: self.profile_id.clone(),
            #[cfg(test)]
            upload_base_override: self.upload_base_override.clone(),
            #[cfg(test)]
            api_base_override: self.api_base_override.clone(),
            #[cfg(test)]
            test_access_token: self.test_access_token.clone(),
        }
    }

    /// Bind this provider to a server profile so OAuth tokens are stored
    /// under the per-profile vault key. Issue #214.
    /// Keep token refresh in the account selected by the CLI or MCP profile.
    pub fn with_credential_user(mut self, user_id: Option<i64>) -> Self {
        self.oauth_manager = self.oauth_manager.with_credential_user(user_id);
        self
    }

    pub fn with_profile_id(mut self, profile_id: impl Into<String>) -> Self {
        self.profile_id = profile_id.into();
        self
    }

    /// `API_BASE`, pointed at a local double in tests.
    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.api_base_override {
            return base.as_str();
        }
        API_BASE
    }

    fn upload_api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.upload_base_override {
            return base.as_str();
        }
        UPLOAD_BASE
    }

    /// Delete a chunked upload session without masking the transfer error that
    /// triggered cleanup. A disconnected provider has no usable primary
    /// lifecycle owner, so cleanup becomes an explicit no-op.
    async fn abort_upload_session_best_effort(&self, session_id: &str) {
        if !self.connected {
            return;
        }
        // Best effort with one deadline over the token (which may refresh) and
        // the request: a caller that is already returning an error does not
        // wait out a stalled token endpoint or the client's read timeout.
        let abort = async {
            let Ok(token) = self.get_token().await else {
                return;
            };
            let Ok(header) = Self::bearer_header(&token) else {
                return;
            };
            let abort_url = format!(
                "{}/files/upload_sessions/{}",
                self.upload_api_base(),
                session_id
            );
            let _ = self
                .client
                .delete(&abort_url)
                .header(AUTHORIZATION, header)
                .send()
                .await;
        };
        let _ = tokio::time::timeout(BOX_ABORT_TIMEOUT, abort).await;
    }

    /// Get access token from OAuth manager (returns SecretString for memory zeroization)
    async fn get_token(&self) -> Result<secrecy::SecretString, ProviderError> {
        #[cfg(test)]
        if let Some(ref tok) = self.test_access_token {
            return Ok(secrecy::SecretString::from(tok.clone()));
        }
        let config = OAuthConfig::box_cloud(&self.config.client_id, &self.config.client_secret)
            .with_profile_id(&self.profile_id);
        self.oauth_manager
            .get_valid_token(&config)
            .await
            .map_err(|e| {
                if matches!(e, ProviderError::TargetChanged) {
                    e
                } else {
                    ProviderError::AuthenticationFailed(format!("Box token error: {}", e))
                }
            })
    }

    /// Remove the shared link of file `file_id`, with `if_match` only while
    /// the file still has that etag. A refusal is an error: the link stays
    /// open until Box confirms it is gone.
    async fn unshare_file(
        &self,
        file_id: &str,
        if_match: Option<&str>,
    ) -> Result<(), ProviderError> {
        let token = self.get_token().await?;
        let mut request = self
            .client
            .put(format!(
                "{}/files/{}?fields=shared_link",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?);
        if let Some(etag) = if_match {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        let resp = request
            .json(&serde_json::json!({"shared_link": null}))
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(box_link_status_error(resp, "Box shared link removal failed:").await);
        }
        Ok(())
    }

    /// File `file_id` with its shared link and etag as Box shows them now.
    async fn file_with_link(&self, file_id: &str) -> Result<BoxItemWithLink, ProviderError> {
        let token = self.get_token().await?;
        let resp = self
            .client
            .get(format!(
                "{}/files/{}?fields=shared_link,etag",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(box_link_status_error(resp, "Box file lookup failed:").await);
        }
        resp.json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))
    }

    /// Get authorization header value
    fn bearer_header(token: &secrecy::SecretString) -> Result<HeaderValue, ProviderError> {
        use secrecy::ExposeSecret;
        HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
            .map_err(|e| ProviderError::Other(format!("Invalid Bearer header: {}", e)))
    }

    /// `DELETE /folders/{id}?recursive=` with `recursive` as given: false
    /// refuses a folder that is not empty with `folder_not_empty`
    /// ([`ProviderError::DirectoryNotEmpty`]), true sends it to the trash
    /// with everything in it.
    async fn delete_folder(&mut self, path: &str, recursive: bool) -> Result<(), ProviderError> {
        let folder_id = self.resolve_folder_id(path).await?;
        let token = self.get_token().await?;

        let sent = self
            .client
            .delete(format!(
                "{}/folders/{}?recursive={}",
                self.api_base(),
                folder_id,
                recursive
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await;
        let resp = sent.map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() && status.as_u16() != 204 {
            let body = resp.text().await.unwrap_or_default();
            if body.contains("folder_not_empty") {
                return Err(ProviderError::DirectoryNotEmpty(format!(
                    "{path} is not empty; delete it recursively to remove it with its content"
                )));
            }
            return Err(ProviderError::Other(format!("rmdir failed: {status}")));
        }
        // Not only the folder's own id: every folder cached under it, under
        // any capitalization, is in the trash with it.
        super::forget_cached_subtree_ignoring_case(&mut self.id_cache, &Self::normalize_path(path));

        Ok(())
    }

    /// A positive exact-name match is conclusive: Box enforces sibling-name
    /// uniqueness (case-insensitive; https://developer.box.com/reference/post-folders).
    /// Only absence needs all pages; a short/empty slot page may not be last.
    async fn lookup_items(
        &mut self,
        folder_id: &str,
        path: &str,
        encoded_name: &str,
    ) -> Result<Vec<BoxItem>, ProviderError> {
        let mut offset = 0u64;
        loop {
            let token = self.get_token().await?;
            let response = self
                .client
                .get(format!(
                    "{}/folders/{}/items?fields=name,type,id&limit=1000&offset={offset}",
                    self.api_base(),
                    folder_id
                ))
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .send()
                .await
                .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
            let response = box_lookup_response(response, path).await?;
            let page: BoxItemCollection = response
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
            if page.offset != offset || (page.limit == 0 && offset < page.total_count) {
                return Err(ProviderError::ParseError(
                    "Incomplete Box lookup listing".to_string(),
                ));
            }
            offset = offset
                // Box offsets count slots, including inaccessible/deleted entries.
                // A short or empty page can still have a following page.
                .checked_add(page.limit)
                .ok_or_else(|| {
                    ProviderError::ParseError("Box listing offset overflow".to_string())
                })?;
            if let Some(item) = page
                .entries
                .into_iter()
                .find(|item| item.name == encoded_name)
            {
                return Ok(vec![item]);
            }
            if offset >= page.total_count {
                return Ok(Vec::new());
            }
        }
    }

    /// Resolve a path to a folder ID. A walk that took an id from the cache
    /// is confirmed by one request: the path Box gives for the folder found
    /// must be the path asked for. Another client may have moved a cached
    /// folder away and made a new one under its name, and every operation
    /// under the path would then act inside the moved one; on a mismatch
    /// the ids on the way are forgotten and the path walked again, each name
    /// looked up in the folder the server just returned.
    async fn resolve_folder_id(&mut self, path: &str) -> Result<String, ProviderError> {
        let normalized = Self::normalize_path(path);
        let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        // The deepest folder on the way with a cached id is confirmed before
        // anything is looked up or cached below it: Box's answer lists its
        // whole path, so one request confirms every folder above it too. A
        // folder moved away since (or a path that no longer leads to it)
        // forgets the ids on the way, and the path is walked from the root.
        let deepest = (1..=parts.len()).rev().find_map(|depth| {
            let prefix = format!("/{}", parts[..depth].join("/"));
            self.id_cache
                .get(&prefix)
                .map(|id| (id.clone(), depth, prefix))
        });
        let (mut current_id, start) = match deepest {
            Some((id, depth, prefix)) if self.folder_is_at(&id, &prefix).await? => (id, depth),
            Some(_) => {
                super::forget_cached_ancestors(&mut self.id_cache, &normalized);
                ("0".to_string(), 0)
            }
            None => ("0".to_string(), 0),
        };
        self.walk_folder_id(&parts, start, &mut current_id, path)
            .await?;
        Ok(current_id)
    }

    /// Whether the folder `folder_id` is at `normalized` now: its own name
    /// and the names Box lists on its way from the root, in their stored
    /// (encoded) form. A folder gone (404), or an answer without its
    /// path, is not there.
    async fn folder_is_at(
        &mut self,
        folder_id: &str,
        normalized: &str,
    ) -> Result<bool, ProviderError> {
        #[derive(Deserialize)]
        struct Step {
            id: String,
            name: String,
        }
        #[derive(Deserialize)]
        struct Steps {
            entries: Vec<Step>,
        }
        #[derive(Deserialize)]
        struct Located {
            name: String,
            path_collection: Option<Steps>,
        }
        let token = self.get_token().await?;
        let resp = self
            .client
            .get(format!(
                "{}/folders/{}?fields=name,path_collection",
                self.api_base(),
                folder_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let resp = box_lookup_response(resp, normalized).await?;
        let text = super::version_listing_text(resp).await?;
        let located: Located = serde_json::from_str(&text)
            .map_err(|e| ProviderError::ParseError(super::json_parse_error(&e)))?;
        // An answer that does not say where the folder is confirms nothing.
        let Some(steps) = located.path_collection else {
            return Ok(false);
        };
        let found = steps
            .entries
            .iter()
            .filter(|step| step.id != "0")
            .map(|step| step.name.as_str())
            .chain(std::iter::once(located.name.as_str()));
        let wanted = normalized
            .split('/')
            .filter(|part| !part.is_empty())
            .map(|part| crate::restricted_chars::encode_leaf(ProviderType::Box, part));
        Ok(found.map(str::to_string).eq(wanted))
    }

    /// The walk behind [`Self::resolve_folder_id`]: from `current_id`, the
    /// folder of the first `start` parts, each later part is looked up live
    /// in the folder Box just returned, and its id cached.
    async fn walk_folder_id(
        &mut self,
        parts: &[&str],
        start: usize,
        current_id: &mut String,
        path: &str,
    ) -> Result<(), ProviderError> {
        for (depth, &part) in parts.iter().enumerate().skip(start) {
            let built_path = format!("/{}", parts[..=depth].join("/"));
            // Box returns names in their stored ENCODED form (a name a user
            // could not otherwise create round-trips via reversible encoding),
            // so match the encoded leaf. The `id_cache` and error text keep the
            // user's original spelling.
            let encoded_part = crate::restricted_chars::encode_leaf(ProviderType::Box, part);
            let items = self
                .lookup_items(current_id.as_str(), path, &encoded_part)
                .await?;
            let found = items
                .iter()
                .find(|item| item.name == encoded_part && item.item_type == "folder");

            match found {
                Some(folder) => {
                    *current_id = folder.id.clone();
                    self.id_cache.insert(built_path, current_id.clone());
                }
                None => return Err(ProviderError::NotFound(part.to_string())),
            }
        }
        Ok(())
    }

    /// Resolve a file path to its ID
    async fn resolve_file_id(&mut self, path: &str) -> Result<String, ProviderError> {
        let normalized = Self::normalize_path(path);
        let (parent_path, file_name) = match normalized.rfind('/') {
            Some(pos) if pos > 0 => (&normalized[..pos], &normalized[pos + 1..]),
            _ => ("/", normalized.trim_start_matches('/')),
        };

        let parent_id = self.resolve_folder_id(parent_path).await?;
        let encoded_name = crate::restricted_chars::encode_leaf(ProviderType::Box, file_name);
        let items = self.lookup_items(&parent_id, path, &encoded_name).await?;
        items
            .iter()
            .find(|item| item.name == encoded_name && item.item_type == "file")
            .map(|item| item.id.clone())
            .ok_or_else(|| ProviderError::NotFound(file_name.to_string()))
    }

    fn normalize_path(path: &str) -> String {
        let p = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{}", path)
        };
        if p.len() > 1 {
            p.trim_end_matches('/').to_string()
        } else {
            p
        }
    }

    /// Resolve a path to (id, type) where type is "file" or "folder"
    async fn resolve_item_id_and_type(
        &mut self,
        path: &str,
    ) -> Result<(String, String), ProviderError> {
        let normalized = Self::normalize_path(path);
        let (parent_path, item_name) = match normalized.rfind('/') {
            Some(pos) if pos > 0 => (&normalized[..pos], &normalized[pos + 1..]),
            _ => ("/", normalized.trim_start_matches('/')),
        };

        let parent_id = self.resolve_folder_id(parent_path).await?;
        let encoded_name = crate::restricted_chars::encode_leaf(ProviderType::Box, item_name);
        let items = self.lookup_items(&parent_id, path, &encoded_name).await?;
        items
            .iter()
            .find(|item| item.name == encoded_name)
            .map(|item| (item.id.clone(), item.item_type.clone()))
            .ok_or_else(|| ProviderError::NotFound(item_name.to_string()))
    }

    // ── Box-Specific Features ───────────────────────────────────────

    /// List items in trash (paginated)
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let mut all_entries = Vec::new();
        let mut offset: u64 = 0;
        const PAGE_LIMIT: u64 = 1000;

        loop {
            let token = self.get_token().await?;
            let url = format!(
                "{}/folders/trash/items?fields=name,type,id,size,modified_at,trashed_at,parent&limit={}&offset={}",
                self.api_base(), PAGE_LIMIT, offset
            );
            let resp = self
                .client
                .get(&url)
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .send()
                .await
                .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

            if !resp.status().is_success() {
                return Err(box_error_from_response(resp, "List trash failed:").await);
            }

            let page: BoxTrashCollection = resp
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

            for item in &page.entries {
                let mut metadata = HashMap::new();
                metadata.insert("id".to_string(), item.id.clone());
                metadata.insert("item_type".to_string(), item.item_type.clone());
                if let Some(ref t) = item.trashed_at {
                    metadata.insert("trashed_at".to_string(), t.clone());
                }
                if let Some(ref parent) = item.parent {
                    metadata.insert("parent_id".to_string(), parent.id.clone());
                }

                let name = crate::restricted_chars::decode_leaf(ProviderType::Box, &item.name);
                all_entries.push(RemoteEntry {
                    path: format!("/Trash/{}", name),
                    name,
                    is_dir: item.item_type == "folder",
                    size: item.size.unwrap_or(0),
                    modified: item.modified_at.clone(),
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata,
                });
            }

            if page.entries.is_empty() || all_entries.len() as u64 >= page.total_count {
                break;
            }
            offset += page.entries.len() as u64;
        }

        info!("Box: listed {} trash items", all_entries.len());
        Ok(all_entries)
    }

    /// Move files to trash (Box delete = soft delete to trash)
    pub async fn trash_files(&mut self, paths: &[String]) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        for path in paths {
            let (item_id, item_type) = self.resolve_item_id_and_type(path).await?;
            let token = self.get_token().await?;

            let endpoint = if item_type == "folder" {
                "folders"
            } else {
                "files"
            };
            let url = format!("{}/{}/{}", self.api_base(), endpoint, item_id);

            let sent = self
                .client
                .delete(&url)
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .send()
                .await;
            // The folder ids cached for the item and everything under it,
            // under any capitalization, may now point into the trash.
            super::forget_cached_subtree_ignoring_case(
                &mut self.id_cache,
                &Self::normalize_path(path),
            );
            let resp = sent.map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

            if !resp.status().is_success() {
                return Err(box_error_from_response(resp, "Trash failed:").await);
            }
            info!("Box: trashed {} {}", item_type, path);
        }
        Ok(())
    }

    /// Restore an item from trash
    pub async fn restore_from_trash(
        &mut self,
        item_id: &str,
        item_type: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let token = self.get_token().await?;
        let endpoint = if item_type == "folder" {
            "folders"
        } else {
            "files"
        };
        let url = format!("{}/{}/{}", self.api_base(), endpoint, item_id);

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body("{}")
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(box_error_from_response(resp, "Restore failed:").await);
        }
        info!("Box: restored {} {} from trash", item_type, item_id);
        Ok(())
    }

    /// Permanently delete an item from trash
    pub async fn permanent_delete_from_trash(
        &mut self,
        item_id: &str,
        item_type: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let token = self.get_token().await?;
        let endpoint = if item_type == "folder" {
            "folders"
        } else {
            "files"
        };
        let url = format!("{}/{}/{}/trash", self.api_base(), endpoint, item_id);

        let resp = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(box_error_from_response(resp, "Permanent delete failed:").await);
        }
        info!(
            "Box: permanently deleted {} {} from trash",
            item_type, item_id
        );
        Ok(())
    }

    /// List comments on a file
    pub async fn list_comments(&mut self, path: &str) -> Result<Vec<BoxComment>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let url = format!(
            "{}/files/{}/comments?fields=message,created_at,created_by&limit=100",
            self.api_base(),
            file_id
        );
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(box_error_from_response(resp, "List comments failed:").await);
        }

        let result: BoxCommentCollection = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        Ok(result.entries)
    }

    /// Add a comment to a file
    pub async fn add_comment(&mut self, path: &str, message: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/comments", self.api_base());
        let body = serde_json::json!({
            "item": { "id": file_id, "type": "file" },
            "message": message,
        });

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Add comment failed: {}",
                sanitize_api_error(&body_text)
            )));
        }
        info!("Box: added comment to {}", path);
        Ok(())
    }

    /// Delete a comment by ID
    pub async fn delete_comment(&mut self, comment_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let token = self.get_token().await?;
        let url = format!("{}/comments/{}", self.api_base(), comment_id);

        let resp = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Delete comment failed: {}",
                sanitize_api_error(&body)
            )));
        }
        info!("Box: deleted comment {}", comment_id);
        Ok(())
    }

    /// List collaborations on a file or folder
    pub async fn list_collaborations(
        &mut self,
        path: &str,
    ) -> Result<Vec<BoxCollaboration>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let (item_id, item_type) = self.resolve_item_id_and_type(path).await?;
        let token = self.get_token().await?;

        let endpoint = if item_type == "folder" {
            "folders"
        } else {
            "files"
        };
        let url = format!(
            "{}/{}/{}/collaborations",
            self.api_base(),
            endpoint,
            item_id
        );

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "List collaborations failed: {}",
                sanitize_api_error(&body)
            )));
        }

        let result: BoxCollabCollection = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        Ok(result.entries)
    }

    /// Add a collaboration (invite user by email)
    pub async fn add_collaboration(
        &mut self,
        path: &str,
        email: &str,
        role: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let (item_id, item_type) = self.resolve_item_id_and_type(path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/collaborations", self.api_base());
        let body = serde_json::json!({
            "item": { "id": item_id, "type": item_type },
            "accessible_by": { "type": "user", "login": email },
            "role": role,
        });

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Add collaboration failed: {}",
                sanitize_api_error(&body_text)
            )));
        }
        info!("Box: added collaboration for {} on {}", email, path);
        Ok(())
    }

    /// Remove a collaboration by ID
    pub async fn remove_collaboration(&mut self, collab_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let token = self.get_token().await?;
        let url = format!("{}/collaborations/{}", self.api_base(), collab_id);

        let resp = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Remove collaboration failed: {}",
                sanitize_api_error(&body)
            )));
        }
        info!("Box: removed collaboration {}", collab_id);
        Ok(())
    }

    /// Apply watermark to a file
    pub async fn set_watermark(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/files/{}/watermark", self.api_base(), file_id);
        let body = r#"{"watermark":{"imprint":"default"}}"#;

        let resp = self
            .client
            .put(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(body)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Set watermark failed: {}",
                sanitize_api_error(&body_text)
            )));
        }
        info!("Box: watermark applied to {}", path);
        Ok(())
    }

    /// Remove watermark from a file
    pub async fn remove_watermark(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/files/{}/watermark", self.api_base(), file_id);

        let resp = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Remove watermark failed: {}",
                sanitize_api_error(&body)
            )));
        }
        info!("Box: watermark removed from {}", path);
        Ok(())
    }

    /// Set tags on a file or folder
    pub async fn set_tags(&mut self, path: &str, tags: &[String]) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let (item_id, item_type) = self.resolve_item_id_and_type(path).await?;
        let token = self.get_token().await?;

        let endpoint = if item_type == "folder" {
            "folders"
        } else {
            "files"
        };
        let url = format!("{}/{}/{}", self.api_base(), endpoint, item_id);
        let body = serde_json::json!({ "tags": tags });

        let resp = self
            .client
            .put(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Set tags failed: {}",
                sanitize_api_error(&body_text)
            )));
        }
        info!("Box: tags set on {} -> {:?}", path, tags);
        Ok(())
    }

    /// Lock a folder (prevent move/delete)
    pub async fn lock_folder(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let folder_id = self.resolve_folder_id(path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/folder_locks", self.api_base());
        let body = serde_json::json!({
            "folder": { "type": "folder", "id": folder_id },
            "locked_operations": { "move": true, "delete": true },
        });

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Lock folder failed: {}",
                sanitize_api_error(&body_text)
            )));
        }
        info!("Box: folder locked {}", path);
        Ok(())
    }

    /// Unlock a folder by lock ID
    pub async fn unlock_folder(&mut self, lock_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let token = self.get_token().await?;
        let url = format!("{}/folder_locks/{}", self.api_base(), lock_id);

        let resp = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Unlock folder failed: {}",
                sanitize_api_error(&body)
            )));
        }
        info!("Box: folder unlocked (lock {})", lock_id);
        Ok(())
    }

    /// List folder locks
    pub async fn list_folder_locks(
        &mut self,
        path: &str,
    ) -> Result<Vec<BoxFolderLock>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let folder_id = self.resolve_folder_id(path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/folder_locks?folder_id={}", self.api_base(), folder_id);

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "List folder locks failed: {}",
                sanitize_api_error(&body)
            )));
        }

        let result: BoxFolderLockCollection = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        Ok(result.entries)
    }

    /// Open a Box chunked upload session for `remote_path` of `total_size`
    /// bytes and return the parsed session metadata. Handles the new-file
    /// vs new-version branch (Box returns `item_name_in_use` and we retry
    /// against `/files/<id>/upload_sessions`). Shared by the legacy
    /// `chunked_upload_session` orchestrator and the shaped-graph trait
    /// path so both agree on session lifecycle.
    async fn open_chunked_upload_session(
        &mut self,
        remote_path: &str,
        total_size: u64,
    ) -> Result<BoxMultipartMeta, ProviderError> {
        #[derive(Deserialize)]
        struct UploadSessionResponse {
            id: String,
            part_size: u64,
            session_endpoints: Option<SessionEndpoints>,
        }
        #[derive(Deserialize)]
        struct SessionEndpoints {
            upload_part: Option<String>,
            commit: Option<String>,
        }

        let normalized = Self::normalize_path(remote_path);
        let (parent_path, file_name) = match normalized.rfind('/') {
            Some(pos) if pos > 0 => (&normalized[..pos], &normalized[pos + 1..]),
            _ => ("/", normalized.trim_start_matches('/')),
        };
        let parent_id = self.resolve_folder_id(parent_path).await?;
        // Store the new leaf under its reversible encoded form.
        let file_name = crate::restricted_chars::encode_leaf(ProviderType::Box, file_name);

        let session_body = serde_json::json!({
            "file_name": file_name,
            "folder_id": parent_id,
            "file_size": total_size,
        });
        let session_url = format!("{}/files/upload_sessions", self.upload_api_base());

        let token = self.get_token().await?;
        let response = self
            .client
            .post(&session_url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, "application/json")
            .body(session_body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        let session_resp = if response.status().is_success() {
            response
        } else {
            // Box returns `item_name_in_use` when the file already exists:
            // open a new-version session against the existing file id.
            let text = response.text().await.unwrap_or_default();
            if text.contains("item_name_in_use") {
                let file_id = self.resolve_file_id(remote_path).await?;
                let ver_body = serde_json::json!({ "file_size": total_size });
                let ver_url = format!(
                    "{}/files/{}/upload_sessions",
                    self.upload_api_base(),
                    file_id
                );
                let token2 = self.get_token().await?;
                let ver_resp = self
                    .client
                    .post(&ver_url)
                    .header(AUTHORIZATION, Self::bearer_header(&token2)?)
                    .header(CONTENT_TYPE, "application/json")
                    .body(ver_body.to_string())
                    .send()
                    .await
                    .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
                if !ver_resp.status().is_success() {
                    let t = ver_resp.text().await.unwrap_or_default();
                    return Err(ProviderError::TransferFailed(format!(
                        "Box upload_sessions (version) failed: {}",
                        sanitize_api_error(&t)
                    )));
                }
                ver_resp
            } else {
                return Err(ProviderError::TransferFailed(format!(
                    "Box upload_sessions failed: {}",
                    sanitize_api_error(&text)
                )));
            }
        };

        let parsed: UploadSessionResponse = session_resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        let upload_part_url = parsed
            .session_endpoints
            .as_ref()
            .and_then(|e| e.upload_part.clone())
            .unwrap_or_else(|| {
                format!(
                    "{}/files/upload_sessions/{}",
                    self.upload_api_base(),
                    parsed.id
                )
            });
        let commit_url = parsed
            .session_endpoints
            .as_ref()
            .and_then(|e| e.commit.clone())
            .unwrap_or_else(|| {
                format!(
                    "{}/files/upload_sessions/{}/commit",
                    self.upload_api_base(),
                    parsed.id
                )
            });

        Ok(BoxMultipartMeta {
            session_id: parsed.id,
            upload_part_url,
            commit_url,
            total: total_size,
            part: parsed.part_size,
            local_path: String::new(),
        })
    }

    /// Upload data in chunks via a Box upload session, then commit
    async fn chunked_upload_session(
        &self,
        session_resp: reqwest::Response,
        local_path: &str,
        source: super::upload_source::UploadSource,
        progress: &super::upload_progress::UploadProgress,
    ) -> Result<(), ProviderError> {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        use sha1::{Digest, Sha1};
        use tokio::io::AsyncReadExt;

        #[derive(Deserialize)]
        struct UploadSession {
            id: String,
            session_endpoints: Option<SessionEndpoints>,
            part_size: u64,
        }
        #[derive(Deserialize)]
        struct SessionEndpoints {
            upload_part: Option<String>,
            commit: Option<String>,
        }

        let session: UploadSession = session_resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        let chunk_size = session.part_size as usize;
        let upload_part_url = session
            .session_endpoints
            .as_ref()
            .and_then(|e| e.upload_part.clone())
            .unwrap_or_else(|| {
                format!(
                    "{}/files/upload_sessions/{}",
                    self.upload_api_base(),
                    session.id
                )
            });
        let commit_url = session
            .session_endpoints
            .as_ref()
            .and_then(|e| e.commit.clone())
            .unwrap_or_else(|| {
                format!(
                    "{}/files/upload_sessions/{}/commit",
                    self.upload_api_base(),
                    session.id
                )
            });

        // Stream from file handle instead of buffered &[u8]
        // Every failure after the session exists, the commit included, deletes
        // it, so the parts it already holds do not wait for Box to expire it.
        let sent = async {
            let total_size = source.size();
            let mut file = tokio::fs::File::open(local_path)
                .await
                .map_err(ProviderError::IoError)?;
            let mut parts: Vec<serde_json::Value> = Vec::new();
            let mut offset: u64 = 0;
            let mut whole_sha1 = Sha1::new();

            while offset < total_size {
                let remaining = (total_size - offset) as usize;
                let this_chunk = std::cmp::min(chunk_size, remaining);
                let mut chunk = vec![0u8; this_chunk];
                file.read_exact(&mut chunk)
                    .await
                    .map_err(ProviderError::IoError)?;

                let chunk_sha1 = {
                    let mut h = Sha1::new();
                    h.update(&chunk);
                    BASE64.encode(h.finalize())
                };
                whole_sha1.update(&chunk);

                let token = self.get_token().await?;
                let end = offset + this_chunk as u64;
                let content_range = format!("bytes {}-{}/{}", offset, end - 1, total_size);

                let resp = self
                    .client
                    .put(&upload_part_url)
                    .header(AUTHORIZATION, Self::bearer_header(&token)?)
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .header("Content-Range", &content_range)
                    .header("Digest", format!("sha={}", chunk_sha1))
                    .body(chunk)
                    .send()
                    .await
                    .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

                if !resp.status().is_success() {
                    let t = resp.text().await.unwrap_or_default();
                    return Err(ProviderError::TransferFailed(format!(
                        "Chunk upload failed: {}",
                        sanitize_api_error(&t)
                    )));
                }

                let part_resp: serde_json::Value = resp
                    .json()
                    .await
                    .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

                if let Some(part) = part_resp.get("part") {
                    parts.push(part.clone());
                }

                offset = end;
                progress.report(offset);
            }

            // The whole-file SHA-1 is computed from the bytes read, so Box
            // cannot tell a file rewritten during the read from the one on disk.
            source.ensure_unchanged("Box chunked upload").await?;

            let file_sha1 = BASE64.encode(whole_sha1.finalize());
            let commit_body = serde_json::json!({"parts": parts});
            self.commit_upload_session(&commit_url, &commit_body, &file_sha1)
                .await
        }
        .await;
        if let Err(e) = sent {
            self.abort_upload_session_best_effort(&session.id).await;
            return Err(e);
        }

        progress.complete();
        Ok(())
    }

    /// Commit an upload session: `POST {commit_url}` with the parts and the
    /// whole-file SHA-1. Box answers 201 with the file, or 202 Accepted while
    /// it is still processing the parts: then the file does not exist yet,
    /// and the documented answer is to send the commit again after the
    /// response's `Retry-After` seconds. A 202 used to be taken as success,
    /// so an upload could be reported done with no file behind it. The
    /// commit is repeated up to [`BOX_COMMIT_MAX_ATTEMPTS`] times and for at
    /// most [`BOX_COMMIT_MAX_WAIT`]; a session still processing after that
    /// is an error.
    async fn commit_upload_session(
        &self,
        commit_url: &str,
        commit_body: &serde_json::Value,
        file_sha1: &str,
    ) -> Result<(), ProviderError> {
        let started = std::time::Instant::now();
        let mut sent = 0;
        for attempt in 1..=BOX_COMMIT_MAX_ATTEMPTS {
            sent = attempt;
            let token = self.get_token().await?;
            let resp = self
                .client
                .post(commit_url)
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .header(CONTENT_TYPE, "application/json")
                .header("Digest", format!("sha={}", file_sha1))
                .json(commit_body)
                .send()
                .await
                .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

            let status = resp.status();
            let retry_header = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            if status.as_u16() == 202 {
                // Retry-After in seconds; an HTTP-date, which Box is not seen
                // to send, falls back to the default wait.
                let wait = retry_header
                    .as_deref()
                    .and_then(super::retry_after::parse_retry_after_seconds)
                    .unwrap_or(BOX_COMMIT_DEFAULT_WAIT)
                    .min(BOX_COMMIT_WAIT_CAP);
                if attempt == BOX_COMMIT_MAX_ATTEMPTS
                    || started.elapsed() + wait > BOX_COMMIT_MAX_WAIT
                {
                    break;
                }
                tokio::time::sleep(wait).await;
                continue;
            }
            if status.is_success() {
                return Ok(());
            }
            let text = resp.text().await.unwrap_or_default();
            let mut msg = format!(
                "Box commit failed (HTTP {}): {}",
                status,
                sanitize_api_error(&text)
            );
            if let Some(tail) = box_retry_marker_tail(status.as_u16(), retry_header.as_deref()) {
                msg.push_str(&tail);
            }
            return Err(ProviderError::TransferFailed(msg));
        }
        Err(ProviderError::TransferFailed(format!(
            "Box commit failed: the upload session was still processing its parts after {} commits over {}s",
            sent,
            started.elapsed().as_secs()
        )))
    }
}

impl BoxProvider {
    fn apply_user_response(&mut self, body: &serde_json::Value) {
        if let Some(login) = body["login"].as_str() {
            self.account_email = Some(login.to_string());
        }
        self.account_id = body["id"].as_str().map(str::to_string);
    }

    fn resume_account(&self) -> Option<String> {
        self.sync_namespace_identity()
            .or_else(|| self.account_email.clone())
    }
}

#[async_trait]
impl StorageProvider for BoxProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        self.oauth_manager
            .sync_owner_identity(
                &OAuthConfig::box_cloud(&self.config.client_id, &self.config.client_secret)
                    .with_profile_id(&self.profile_id),
            )
            .map(Some)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Box
    }

    fn display_name(&self) -> String {
        "Box".to_string()
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self
            .account_id
            .as_deref()
            .filter(|account_id| !account_id.trim().is_empty())?;
        self.connected
            .then(|| serde_json::json!(["box", account_id]).to_string())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        // Verify token works
        let token = self.get_token().await?;

        let resp = self
            .client
            .get(format!("{}/users/me", self.api_base()))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::AuthenticationFailed(
                "Box authentication failed".to_string(),
            ));
        }

        // Parse account identity from user info
        if let Ok(body) = resp.json::<serde_json::Value>().await {
            self.apply_user_response(&body);
        }

        self.connected = true;
        self.current_path = "/".to_string();
        self.current_folder_id = "0".to_string();
        info!("Connected to Box");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.id_cache.clear();
        self.id_cache.insert("/".to_string(), "0".to_string());
        self.account_id = None;
        self.account_email = None;
        Ok(())
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // The current folder is resolved by its path like any other: the id
        // stored at `cd` may be of a folder moved away since, and another
        // folder may have taken its place.
        let folder_id = if path == "." || path.is_empty() {
            let current = self.current_path.clone();
            self.resolve_folder_id(&current).await?
        } else {
            self.resolve_folder_id(path).await?
        };

        let base_path = if path == "." || path.is_empty() {
            self.current_path.clone()
        } else {
            Self::normalize_path(path)
        };

        // Paginated listing: offset-based, 1000 items per page
        let mut all_items: Vec<BoxItem> = Vec::new();
        let mut offset: u64 = 0;
        const PAGE_LIMIT: u64 = 1000;

        loop {
            let token = self.get_token().await?;
            let url = format!(
                "{}/folders/{}/items?fields=name,type,id,size,modified_at,watermark_info,tags,sha1&limit={}&offset={}",
                self.api_base(), folder_id, PAGE_LIMIT, offset
            );

            let resp = self
                .client
                .get(&url)
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .send()
                .await
                .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(ProviderError::ServerError(format!(
                    "Box API error {}: {}",
                    status,
                    sanitize_api_error(&body)
                )));
            }

            let page: BoxItemCollection = resp
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

            let page_count = page.entries.len() as u64;
            all_items.extend(page.entries);

            // Stop if we've fetched all items or no more entries returned
            if all_items.len() as u64 >= page.total_count || page_count == 0 {
                break;
            }
            offset += page_count;
        }

        let entries = all_items
            .into_iter()
            .map(|item| {
                let is_dir = item.item_type == "folder";
                // Decode the stored name to the user's original spelling, and
                // build the path from it so it (and the `id_cache` key below,
                // which `resolve_folder_id` looks up in original form) stay
                // consistent with the rest of the provider.
                let name = crate::restricted_chars::decode_leaf(ProviderType::Box, &item.name);
                let entry_path = if base_path == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", base_path, name)
                };
                let is_watermarked = item
                    .watermark_info
                    .as_ref()
                    .and_then(|wi| wi.is_watermarked)
                    .unwrap_or(false);

                RemoteEntry {
                    name,
                    path: entry_path,
                    is_dir,
                    size: item.size.unwrap_or(0),
                    modified: item.modified_at,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: {
                        let mut m = HashMap::new();
                        m.insert("id".to_string(), item.id);
                        if is_watermarked {
                            m.insert("watermarked".to_string(), "true".to_string());
                        }
                        if !item.tags.is_empty() {
                            m.insert("box_tags".to_string(), item.tags.join(","));
                        }
                        if !is_dir {
                            if let Some(ref s) = item.sha1 {
                                m.insert("sha1".to_string(), s.to_ascii_lowercase());
                            }
                        }
                        m
                    },
                }
            })
            .collect::<Vec<_>>();

        // Update folder ID cache from results
        for entry in &entries {
            if entry.is_dir {
                if let Some(id) = entry.metadata.get("id") {
                    self.id_cache.insert(entry.path.clone(), id.clone());
                }
            }
        }

        Ok(entries)
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let new_path = if path.starts_with('/') {
            Self::normalize_path(path)
        } else {
            let base = if self.current_path == "/" {
                String::new()
            } else {
                self.current_path.clone()
            };
            Self::normalize_path(&format!("{}/{}", base, path))
        };

        let folder_id = self.resolve_folder_id(&new_path).await?;
        self.current_path = new_path;
        self.current_folder_id = folder_id;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path == "/" {
            return Ok(());
        }
        let parent = match self.current_path.rfind('/') {
            Some(0) => "/".to_string(),
            Some(pos) => self.current_path[..pos].to_string(),
            None => "/".to_string(),
        };
        self.cd(&parent).await
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use futures_util::StreamExt;

        let file_id = self.resolve_file_id(remote_path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/files/{}/content", self.api_base(), file_id);
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download failed: {}",
                resp.status()
            )));
        }

        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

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
        let file_id = self.resolve_file_id(remote_path).await?;
        let token = self.get_token().await?;
        let url = format!("{}/files/{}/content", self.api_base(), file_id);
        let auth = Self::bearer_header(&token)?;
        let account = self.resume_account();

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "box",
                self.api_base(),
                &super::atomic_write::ResumeSource::account(&self.profile_id, account.as_deref()),
                &file_id,
            ),
            |range_header| {
                let mut req = self.client.get(&url).header(AUTHORIZATION, auth.clone());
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
        let file_id = self.resolve_file_id(remote_path).await?;
        let token = self.get_token().await?;

        let url = format!("{}/files/{}/content", self.api_base(), file_id);
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download failed: {}",
                resp.status()
            )));
        }

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(resp, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let normalized = Self::normalize_path(remote_path);
        let (parent_path, file_name) = match normalized.rfind('/') {
            Some(pos) if pos > 0 => (&normalized[..pos], &normalized[pos + 1..]),
            _ => ("/", normalized.trim_start_matches('/')),
        };
        // Store the new leaf under its reversible encoded form (used by both the
        // chunked-session and the small-file multipart code paths below).
        let file_name = crate::restricted_chars::encode_leaf(ProviderType::Box, file_name);

        let parent_id = self.resolve_folder_id(parent_path).await?;
        // The size the session declares and the parts cover is the one the
        // source check compares against before the commit, so both come from
        // one observation of the file.
        let source = super::upload_source::UploadSource::observe(local_path).await?;
        let total_size = source.size();

        const CHUNKED_THRESHOLD: u64 = 50 * 1024 * 1024; // 50MB

        if total_size > CHUNKED_THRESHOLD {
            // Chunked upload session for large files: stream from file handle.
            // Each acknowledged part moves the bar; 100 percent waits for the
            // commit (see `UploadProgress`).
            let progress = super::upload_progress::UploadProgress::new(on_progress, total_size);
            let token = self.get_token().await?;

            // Step 1: Create upload session
            let session_body = serde_json::json!({
                "file_name": file_name,
                "folder_id": parent_id,
                "file_size": total_size
            });

            let session_url = format!("{}/files/upload_sessions", self.upload_api_base());
            let session_resp = self
                .client
                .post(&session_url)
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .header(CONTENT_TYPE, "application/json")
                .body(session_body.to_string())
                .send()
                .await
                .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

            if !session_resp.status().is_success() {
                let text = session_resp.text().await.unwrap_or_default();
                // If conflict, try upload new version session
                if text.contains("item_name_in_use") {
                    let file_id = self.resolve_file_id(remote_path).await?;
                    let token2 = self.get_token().await?;
                    let ver_body = serde_json::json!({"file_size": total_size});
                    let ver_url = format!(
                        "{}/files/{}/upload_sessions",
                        self.upload_api_base(),
                        file_id
                    );
                    let ver_resp = self
                        .client
                        .post(&ver_url)
                        .header(AUTHORIZATION, Self::bearer_header(&token2)?)
                        .header(CONTENT_TYPE, "application/json")
                        .body(ver_body.to_string())
                        .send()
                        .await
                        .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

                    if !ver_resp.status().is_success() {
                        let t = ver_resp.text().await.unwrap_or_default();
                        return Err(ProviderError::TransferFailed(format!(
                            "Upload session failed: {}",
                            sanitize_api_error(&t)
                        )));
                    }

                    return self
                        .chunked_upload_session(ver_resp, local_path, source, &progress)
                        .await;
                }
                return Err(ProviderError::TransferFailed(format!(
                    "Upload session failed: {}",
                    sanitize_api_error(&text)
                )));
            }

            return self
                .chunked_upload_session(session_resp, local_path, source, &progress)
                .await;
        }

        // Simple multipart upload for files up to 50 MB, streamed from disk.
        // The body reports the bytes as they go out; 100 percent waits for
        // Box's answer (see `UploadProgress`). An unreadable file fails here
        // with its own IO error, before a request is built around it.
        tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let progress = super::upload_progress::UploadProgress::new(on_progress, total_size);
        progress.start();
        let local = std::path::Path::new(local_path);
        let token = self.get_token().await?;
        let attributes = serde_json::json!({
            "name": file_name,
            "parent": {"id": parent_id}
        });

        let form = reqwest::multipart::Form::new()
            .text("attributes", attributes.to_string())
            .part(
                "file",
                reqwest::multipart::Part::stream_with_length(
                    progress.reopened_file_body(local),
                    total_size,
                )
                .file_name(file_name.to_string()),
            );

        let url = format!("{}/files/content", self.upload_api_base());
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .multipart(form)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            if body.contains("item_name_in_use") {
                // A new version: the whole file again, the bar holding where
                // the refused attempt left it until this one passes it.
                let file_id = self.resolve_file_id(remote_path).await?;
                let token2 = self.get_token().await?;

                let form2 = reqwest::multipart::Form::new().part(
                    "file",
                    reqwest::multipart::Part::stream_with_length(
                        progress.reopened_file_body(local),
                        total_size,
                    )
                    .file_name(file_name.to_string()),
                );

                let url2 = format!("{}/files/{}/content", self.upload_api_base(), file_id);
                let resp2 = self
                    .client
                    .post(&url2)
                    .header(AUTHORIZATION, Self::bearer_header(&token2)?)
                    .multipart(form2)
                    .send()
                    .await
                    .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

                if !resp2.status().is_success() {
                    return Err(ProviderError::TransferFailed(format!(
                        "Upload version failed: {}",
                        resp2.status()
                    )));
                }
            } else {
                return Err(ProviderError::TransferFailed(format!(
                    "Upload failed: {}",
                    sanitize_api_error(&body)
                )));
            }
        }

        progress.complete();
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let normalized = Self::normalize_path(path);
        let (parent_path, folder_name) = match normalized.rfind('/') {
            Some(pos) if pos > 0 => (&normalized[..pos], &normalized[pos + 1..]),
            _ => ("/", normalized.trim_start_matches('/')),
        };
        let folder_name = crate::restricted_chars::encode_leaf(ProviderType::Box, folder_name);

        let parent_id = self.resolve_folder_id(parent_path).await?;
        let token = self.get_token().await?;

        let body = serde_json::json!({
            "name": folder_name,
            "parent": {"id": parent_id}
        });

        let resp = self
            .client
            .post(format!("{}/folders", self.api_base()))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&body)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "mkdir failed: {}",
                sanitize_api_error(&body)
            )));
        }

        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let resp = self
            .client
            .delete(format!("{}/files/{}", self.api_base(), file_id))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() && resp.status().as_u16() != 204 {
            return Err(ProviderError::Other(format!(
                "Delete failed: {}",
                resp.status()
            )));
        }

        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: `recursive=false` makes Box refuse a
        // folder that holds anything (`folder_not_empty`) on the server, so
        // nothing under it can go with it, listed or not.
        self.delete_folder(path, false).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.delete_folder(path, true).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // Box trash listing carries id, item_type ("file"|"folder") and the
        // folder the item was trashed from in metadata. Match by name among
        // the items trashed from the path's folder and dispatch to the
        // existing inherent helper: by name alone, a purge of `/new/a.txt`
        // could take a trashed `/old/a.txt`. Ok(false) when nothing matches,
        // or the folder is no longer there to tell which item is this path;
        // refused when several items of that name were trashed from it.
        let normalized = Self::normalize_path(path);
        let (parent_path, basename) = match normalized.rfind('/') {
            Some(pos) if pos > 0 => (&normalized[..pos], &normalized[pos + 1..]),
            _ => ("/", normalized.trim_start_matches('/')),
        };
        if basename.is_empty() {
            return Ok(false);
        }
        let parent_id = match self.resolve_folder_id(parent_path).await {
            Ok(id) => id,
            Err(ProviderError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let trashed = self.list_trash().await?;
        let from_parent = |e: &&RemoteEntry| e.metadata.get("parent_id") == Some(&parent_id);
        let matches: Vec<(String, String)> = trashed
            .iter()
            .filter(from_parent)
            .filter(|e| e.name == basename)
            .filter_map(|e| {
                let id = e.metadata.get("id")?;
                let kind = e.metadata.get("item_type")?;
                Some((id.clone(), kind.clone()))
            })
            .collect();
        match super::the_one_trashed_item(path, matches)? {
            Some((id, kind)) => {
                self.permanent_delete_from_trash(&id, &kind).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Supports both simple rename and cross-folder move+rename
        let token = self.get_token().await?;
        let new_name = std::path::Path::new(to)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| to.to_string());
        // Store the new leaf encoded (used by both the file and folder branches).
        let new_name = crate::restricted_chars::encode_leaf(ProviderType::Box, &new_name);

        // Resolve destination parent folder ID for cross-folder moves
        let from_parent = std::path::Path::new(from)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let to_parent = std::path::Path::new(to)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let cross_folder = from_parent != to_parent;

        // By the item's own endpoint. The file lookup matches the name
        // alone, so it found a folder too, and its id went to `/files`,
        // where Box knows no file by that id: renaming or moving a folder
        // failed.
        let (item_id, item_type) = self.resolve_item_id_and_type(from).await?;
        let endpoint = if item_type == "folder" {
            "folders"
        } else {
            "files"
        };
        let mut body = serde_json::json!({"name": new_name});
        if cross_folder {
            let dest_folder_id = if to_parent.is_empty() || to_parent == "/" {
                "0".to_string()
            } else {
                self.resolve_folder_id(&to_parent).await?
            };
            body["parent"] = serde_json::json!({"id": dest_folder_id});
        }
        let sent = self
            .client
            .put(format!("{}/{}/{}", self.api_base(), endpoint, item_id))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .json(&body)
            .send()
            .await;
        // Whatever the answer, even none (a move Box applied whose answer
        // was lost), the folder ids cached for either path and everything
        // under them may point at the moved item: after `mv /A /B` and a new
        // `mkdir /A`, a `put /A/f` landed in `/B`. Box names ignore letter
        // case, so every capitalization of the paths goes.
        super::forget_cached_subtree_ignoring_case(&mut self.id_cache, &Self::normalize_path(from));
        super::forget_cached_subtree_ignoring_case(&mut self.id_cache, &Self::normalize_path(to));
        let resp = sent.map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(rename_refused(&text, to));
        }

        Ok(())
    }

    /// No: Box refuses a rename onto a taken name (409) and its move has no
    /// overwrite, so there is no one-step replace, and the callers that need
    /// one refuse before they write anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        // By the item's own endpoint, as in `rename`: the file lookup matches
        // the name alone, so for a folder it sent the folder's id to
        // `/files`, whose 404 did not parse as an item (ParseError).
        let normalized = Self::normalize_path(path);
        let (item_id, item_type) = if normalized == "/" {
            ("0".to_string(), "folder".to_string())
        } else {
            self.resolve_item_id_and_type(path).await?
        };
        let is_dir = item_type == "folder";
        let (endpoint, fields) = if is_dir {
            ("folders", "name,type,size,modified_at")
        } else {
            ("files", "name,type,size,modified_at,sha1")
        };
        let token = self.get_token().await?;
        let resp = self
            .client
            .get(format!(
                "{}/{}/{}?fields={}",
                self.api_base(),
                endpoint,
                item_id,
                fields
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        let resp = box_lookup_response(resp, path).await?;

        let item: BoxItem = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        let mut metadata = HashMap::new();
        if !is_dir {
            if let Some(ref s) = item.sha1 {
                metadata.insert("sha1".to_string(), s.to_ascii_lowercase());
            }
        }
        Ok(RemoteEntry {
            name: crate::restricted_chars::decode_leaf(ProviderType::Box, &item.name),
            path: normalized,
            is_dir,
            size: if is_dir { 0 } else { item.size.unwrap_or(0) },
            modified: item.modified_at,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata,
        })
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    /// Server-computed SHA-1 from the Box file metadata (one files.get
    /// call, no content download).
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut out = HashMap::new();
        if let Some(v) = entry.metadata.get("sha1") {
            out.insert("sha1".to_string(), v.clone());
        }
        Ok(out)
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        let entry = self.stat(path).await?;
        Ok(entry.size)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok("Box Cloud Storage (api.box.com)".to_string())
    }

    // Storage info
    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let token = self.get_token().await?;
        let resp = self
            .client
            .get(format!(
                "{}/users/me?fields=space_amount,space_used",
                self.api_base()
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        let user: BoxUser = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        Ok(StorageInfo {
            total: user.space_amount,
            used: user.space_used,
            free: user.space_amount.saturating_sub(user.space_used),
            versioning_bytes: None,
        })
    }

    // Share links
    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: true,
            supports_permissions: true,
            available_permissions: vec!["view".into(), "edit".into()],
            supports_list_links: true,
            supports_revoke: true,
            max_expiration_secs: None,
        }
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let resp = self
            .client
            .get(format!(
                "{}/files/{}?fields=shared_link",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(box_link_status_error(resp, "Failed to get file shared link:").await);
        }

        let item: BoxItemWithLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        if let Some(link) = item.shared_link {
            Ok(vec![ShareLinkInfo {
                id: file_id.clone(),
                url: link.url,
                created_at: None,
                expires_at: link.unshared_at,
                password_protected: link.is_password_enabled.unwrap_or(false),
                permissions: link.effective_access,
            }])
        } else {
            Ok(vec![])
        }
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        let file_id = self.resolve_file_id(path).await?;
        // The create PUT also updates a link the file has already: one that
        // then lacks what was asked is left to its recipients, not removed.
        // Its etag guards the PUT, so a link another client sets meanwhile
        // is neither updated nor taken for this one.
        let before = self.file_with_link(&file_id).await?;
        // What the link the file has already says is decided before anything
        // is written: the PUT asks for open access, so it would widen a link
        // limited to the company or to collaborators, and Box shows only
        // whether a link has a password, never which one.
        let edit_asked = options.permissions.as_deref() == Some("edit");
        // Without the file's etag the PUT would go out unguarded, and could
        // open a link another client sets meanwhile: Box types the etag as
        // optional, and such a file gets no link from here.
        if before.etag.is_none() {
            return Err(ProviderError::Other(
                "Box shows no etag for the file, so a shared link is not made: another client's link set meanwhile could be opened by it; make the link in Box".to_string(),
            ));
        }
        if let Some(existing) = &before.shared_link {
            let refused = if existing.effective_access.as_deref() != Some("open") {
                Some("is not open to anyone with the link, and AeroFTP does not widen it")
            } else if !edit_asked && existing.effective_permission.as_deref() == Some("can_edit") {
                Some("lets its recipients edit, so it is no view link")
            } else if options.password.is_some() && existing.is_password_enabled != Some(false) {
                Some("has a password already, or Box does not say, and Box never shows which one, so a new one could not be confirmed")
            } else {
                None
            };
            if let Some(why) = refused {
                return Err(ProviderError::Other(format!(
                    "The file's existing Box shared link {why}; it was left as it is, so change or remove it in Box"
                )));
            }
        }
        let token = self.get_token().await?;

        // Box API: shared_link with access, password, unshared_at, permissions
        // password and unshared_at require paid Box account
        let mut shared_link = serde_json::json!({"access": "open"});
        if let Some(ref pw) = options.password {
            shared_link["password"] = serde_json::json!(pw);
        }
        let deadline = match options.expires_in_secs {
            Some(secs) => Some(super::share_link_deadline(chrono::Utc::now(), secs)?),
            None => None,
        };
        if let Some(deadline) = deadline {
            shared_link["unshared_at"] =
                serde_json::json!(deadline.format("%Y-%m-%dT%H:%M:%S-00:00").to_string());
        }
        if let Some(ref perms) = options.permissions {
            let can_edit = perms == "edit";
            shared_link["permissions"] = serde_json::json!({
                "can_download": true,
                "can_edit": can_edit
            });
        }
        let body = serde_json::json!({"shared_link": shared_link});

        let mut request = self
            .client
            .put(format!(
                "{}/files/{}?fields=shared_link,etag",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?);
        if let Some(etag) = before.etag.as_deref() {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        let resp = request
            .json(&body)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        if !resp.status().is_success() {
            // The refusal can repeat the password sent and a link's URL: the
            // one the file had, or one another client set after it was read.
            return Err(box_link_status_error(resp, "Box share link failed:").await);
        }

        let item: BoxItemWithLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        let link = item.shared_link.ok_or_else(|| {
            ProviderError::Other("Box returned no shared link for the file".to_string())
        })?;

        // A link without the password or the expiry asked for is not handed
        // out: Box keeps one shared link per file, so it is removed again
        // rather than left open to anyone holding the URL.
        // An expiry later than the one asked for (a minute of slack for the
        // clocks) is no expiry the user chose, and one already past is a
        // link that opens nothing.
        let expires_in_time = |deadline: chrono::DateTime<chrono::Utc>| {
            link.unshared_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| {
                    at <= deadline + chrono::Duration::seconds(60) && at > chrono::Utc::now()
                })
        };
        // Box states the role apart from the settings sent: edit access is
        // handed out only when stated, and a link that lets recipients edit
        // is not handed out as a view link.
        let edit = edit_asked;
        let role = link.effective_permission.as_deref();
        let missing = if options.password.is_some() && link.is_password_enabled != Some(true) {
            Some("the password")
        } else if deadline.is_some_and(|deadline| !expires_in_time(deadline)) {
            Some("the expiry")
        } else if edit && role != Some("can_edit") {
            Some("edit access")
        } else if !edit && !matches!(role, Some("can_download") | Some("can_preview")) {
            // Unstated or unknown, the role does not say recipients cannot
            // edit.
            Some("view-only access")
        } else {
            None
        };
        if let Some(missing) = missing {
            if before.shared_link.is_some() {
                return Err(ProviderError::Other(format!(
                    "The file's existing Box shared link came back without {missing}; it was left in place for its recipients, and its settings may have changed, so check it in Box"
                )));
            }
            // Removed only while the file is as the create answer showed it
            // (`If-Match` on that answer's etag): a change another client
            // made in between, even to this same link's settings, is not
            // taken away. Box declares the etag optional; an etag read later
            // would already cover such a change, so without one in the
            // answer the link is left, and the error says so.
            let removed = match item.etag.clone() {
                Some(etag) => match self.unshare_file(&file_id, Some(&etag)).await {
                    Ok(()) => "it was removed again",
                    Err(_) => "removing it failed too, so revoke it in Box",
                },
                None => "Box gives no etag to remove it by without risking a link another client set, so revoke it in Box",
            };
            return Err(ProviderError::Other(format!(
                "Box created the shared link without {missing}; {removed}"
            )));
        }

        Ok(ShareLinkResult {
            url: link.url,
            password: None,
            expires_at: link.unshared_at,
        })
    }

    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        let file_id = self.resolve_file_id(path).await?;
        self.unshare_file(&file_id, None).await
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `/files/<id>/copy` + `/folders/<id>/copy`
        // implementation lives on `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let token = self.get_token().await?;
        let to_normalized = Self::normalize_path(to);
        let (to_parent, to_name) = match to_normalized.rfind('/') {
            Some(pos) if pos > 0 => (&to_normalized[..pos], &to_normalized[pos + 1..]),
            _ => ("/", to_normalized.trim_start_matches('/')),
        };
        // Store the copy's new leaf encoded (used by file and folder branches).
        let to_name = crate::restricted_chars::encode_leaf(ProviderType::Box, to_name);
        let to_parent_id = self.resolve_folder_id(to_parent).await?;

        // By the item's own endpoint, as in `rename`: the file lookup matches
        // the name alone, so a folder went to `/files/{id}/copy`, which Box
        // answers 404, and a folder could not be copied.
        let (item_id, item_type) = self.resolve_item_id_and_type(from).await?;
        let endpoint = if item_type == "folder" {
            "folders"
        } else {
            "files"
        };
        let body = serde_json::json!({
            "parent": {"id": to_parent_id},
            "name": to_name
        });
        super::copy_stop::stop_if_requested()?;
        let resp = self
            .client
            .post(format!("{}/{}/{}/copy", self.api_base(), endpoint, item_id))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .json(&body)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Copy failed: {}",
                resp.status()
            )));
        }
        Ok(())
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let url = format!(
            "{}/files/{}/thumbnail.png?min_height=256&min_width=256",
            self.api_base(),
            file_id
        );
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::NotFound(
                "No thumbnail available".to_string(),
            ));
        }

        let bytes = resp
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        Ok(format!("data:image/png;base64,{}", BASE64.encode(&bytes)))
    }

    fn supports_versions(&self) -> bool {
        true
    }

    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        super::forget_cached_ancestors(&mut self.id_cache, &Self::normalize_path(path));
        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        // Every page: Box answers `limit` versions from `offset` of
        // `total_count`. A listing cut at its first page would refuse a
        // restore of an older version as not listed.
        let base = format!("{}/files/{}/versions", self.api_base(), file_id);
        let mut versions = BoxVersionCollection {
            entries: Vec::new(),
            total_count: None,
            offset: None,
            limit: None,
        };
        let mut offset: u64 = 0;
        let mut pages = 0usize;
        let mut budget = super::VersionListingBudget::default();
        loop {
            let url = match offset {
                0 => base.clone(),
                offset => format!("{base}?offset={offset}"),
            };
            let resp = self
                .client
                .get(&url)
                .header(AUTHORIZATION, Self::bearer_header(&token)?)
                .send()
                .await
                .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))?;

            if !resp.status().is_success() {
                return Err(ProviderError::Other(format!(
                    "Failed to list versions: {}",
                    resp.status()
                )));
            }

            let text = super::version_listing_text(resp).await?;
            budget.count(text.len(), path)?;
            let page: BoxVersionCollection = serde_json::from_str(&text)
                .map_err(|e| ProviderError::ParseError(super::json_parse_error(&e)))?;
            // The next page starts after the slots this one covers (its
            // offset plus its limit), not after the versions it held: a short
            // or empty page still moves on. A page that does not move on is
            // refused.
            // A page answered at another offset than asked would skip or
            // repeat slots: refused.
            if page.offset.is_some_and(|answered| answered != offset) {
                return Err(ProviderError::ParseError(format!(
                    "Box answered the versions page at offset {} for offset {offset}",
                    page.offset.unwrap_or_default()
                )));
            }
            pages += 1;
            let next = offset
                .checked_add(page.limit.unwrap_or(page.entries.len() as u64))
                .ok_or_else(|| {
                    ProviderError::ParseError(format!(
                        "Box answered a versions page past the last offset after {offset}"
                    ))
                })?;
            let full = page
                .limit
                .is_some_and(|limit| limit > 0 && page.entries.len() as u64 >= limit);
            versions.entries.extend(page.entries);
            match page.total_count {
                Some(total) if next >= total => break,
                Some(_) => {}
                // Without a total only a short page says it is the last: a
                // full one may be followed by more, and ending there would
                // cut the history.
                None if full => {
                    return Err(ProviderError::ParseError(format!(
                        "Box answered a full versions page of {path} without its total, so the \
                         history cannot be read whole"
                    )))
                }
                None => break,
            }
            if next <= offset {
                return Err(ProviderError::ParseError(
                    "Box versions pagination did not advance".into(),
                ));
            }
            // A total that keeps growing never ends the listing: the page
            // count does.
            if pages >= super::VERSION_LISTING_MAX_PAGES {
                return Err(super::version_listing_too_long(path));
            }
            offset = next;
        }

        // The current row is the file whose versions were listed, read by
        // its id, not the path looked up again.
        let file = self.file_entry_of_id(&file_id, path).await?;
        let current = self.current_version_of_id(&file_id, path).await?;
        Ok(versions_in_dialog_order(
            versions,
            &file,
            &file_id,
            current.as_deref(),
        ))
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        super::forget_cached_ancestors(&mut self.id_cache, &Self::normalize_path(path));
        let file_id = self.resolve_file_id(path).await?;
        // A current row bound to what its listing saw is read only while
        // the file still has that version, before and after the body.
        let bound = super::bound_current_row_of(version_id);
        if let Some((listed, _)) = bound {
            if listed != file_id {
                return Err(ProviderError::NotFound(format!(
                    "{path} is now another file (file id {file_id}): list its versions again"
                )));
            }
        }
        let listed_version = bound.map(|(_, version)| version);
        if let Some(listed) = &listed_version {
            if self.current_version_of_id(&file_id, path).await?.as_ref() != Some(listed) {
                return Err(super::current_row_changed(path));
            }
        }
        // A bare `current` is the file as it is now, read the same way as
        // its bound row: a whole body only.
        let current = match box_current_row_of(version_id, &file_id) {
            _ if listed_version.is_some() || version_id == super::CURRENT_VERSION_ID => true,
            Some(false) => {
                return Err(ProviderError::NotFound(format!(
                    "{path} is now another file (file id {file_id}): list its versions again"
                )))
            }
            current => current.is_some(),
        };
        let token = self.get_token().await?;

        // The listed current row is the file it was listed from, by its id.
        let url = if current {
            format!("{}/files/{}/content", self.api_base(), file_id)
        } else {
            format!(
                "{}/files/{}/content?version={}",
                self.api_base(),
                file_id,
                version_id
            )
        };
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Version download failed: {}",
                resp.status()
            )));
        }

        if let Some(listed) = &listed_version {
            let staged =
                super::stage_bound_current_body(resp, local_path, "Download version failed")
                    .await?;
            // Dropped uncommitted on a change: the destination stays.
            if self.current_version_of_id(&file_id, path).await?.as_ref() != Some(listed) {
                return Err(super::current_row_changed(path));
            }
            return staged.commit().await.map_err(ProviderError::IoError);
        }
        super::save_version_body(resp, local_path, "Download version failed").await
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if version_id == super::CURRENT_VERSION_ID
            || version_id.ends_with(&format!(":{}", super::CURRENT_VERSION_ID))
        {
            return Err(ProviderError::NotSupported(
                "This is already the current version".into(),
            ));
        }
        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        super::forget_cached_ancestors(&mut self.id_cache, &Self::normalize_path(path));
        let file_id = self.resolve_file_id(path).await?;
        let token = self.get_token().await?;

        let body = serde_json::json!({"id": version_id});
        let resp = self
            .client
            .post(format!(
                "{}/files/{}/versions/current",
                self.api_base(),
                file_id
            ))
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .json(&body)
            .send()
            .await
            // A connection dropped before the answer, a timeout included, may
            // come after Box promoted the version: a second promotion would
            // make another. Only a request that never connected sent nothing.
            .map_err(|e| {
                super::change_send_error(
                    e,
                    &format!("the restore of version {version_id} of {path}"),
                )
            })?;

        if !resp.status().is_success() {
            let what = format!("the restore of version {version_id} of {path}");
            return Err(
                super::gateway_left_unknown(resp.status(), &what).unwrap_or_else(|| {
                    ProviderError::Other(format!("Restore version failed: {}", resp.status()))
                }),
            );
        }
        // The answer is the version the promotion made: the file's current
        // version must then be that one, not a write of the same size by
        // someone else meanwhile.
        // An answer that cannot be read leaves the promotion accepted but
        // unconfirmed: sending it again would promote twice.
        let promoted = super::version_listing_text(resp)
            .await
            .ok()
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .and_then(|answer| answer.get("id")?.as_str().map(str::to_string));
        let Some(promoted) = promoted else {
            return Err(super::applied_unconfirmed(format!(
                "Box accepted the restore of version {version_id} of {path}, but its answer could \
                 not be read, so the restore is not confirmed: list its versions again before \
                 restoring again"
            )));
        };
        // The path must still lead to the file promoted: the checks below
        // read the versions by path and the head by the file's id, so a file
        // that took the path meanwhile would pass both unseen.
        super::forget_cached_ancestors(&mut self.id_cache, &Self::normalize_path(path));
        let at_path = self.resolve_file_id(path).await.map_err(|e| {
            super::applied_unconfirmed(format!(
                "Box accepted the restore of version {version_id} of {path}, but the file at its \
                 path could not be read ({e}), so the restore is not confirmed: list its versions \
                 again before restoring again"
            ))
        })?;
        if at_path != file_id {
            return Err(super::applied_unconfirmed(format!(
                "Box promoted a version of {path}, but another file is at its path now: list its \
                 versions again"
            )));
        }
        // Bound below: the current version id is read back against the one
        // the answer named.
        let selected = selected.bound_by_the_caller();
        super::confirm_version_restored(self, path, Some(&selected)).await?;
        // The promotion is accepted by now: a failed read of the head must
        // not read as a restore to send again.
        let now = self
            .current_version_of_id(&file_id, path)
            .await
            .map_err(|e| {
                super::applied_unconfirmed(format!(
                    "Box accepted the restore of version {version_id} of {path}, but its current \
                     version could not be read ({e}), so the restore is not confirmed: list its \
                     versions again before restoring again"
                ))
            })?;
        // Promoted, then replaced: the promotion happened, so this is an
        // applied change and never a restore to send again.
        if now.as_deref() != Some(promoted.as_str()) {
            return Err(super::applied_unconfirmed(format!(
                "Box promoted version {promoted} of {path}, but its current version is now {}: \
                 list its versions again",
                now.as_deref().unwrap_or("unknown")
            )));
        }
        Ok(())
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // The search API answers outside the folder or without the hit's real
        // path, and a caller acts on that path.
        super::find_by_walk(self, path, pattern).await
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: BOX_SESSION_THRESHOLD,
            // Box's session response carries the authoritative `part_size`;
            // the runner uses our hint as a planning estimate. 8 MiB
            // matches what most Box sessions return.
            multipart_part_size: BOX_ADVERTISED_PART_SIZE,
            multipart_max_parallel: BOX_TRANSFER_MAX_SESSIONS as u8,
            supports_resume_download: true,
            supports_resume_upload: true,
            supports_server_checksum: true,
            preferred_checksum_algo: Some("sha1".to_string()),
            ..Default::default()
        }
    }

    // DAG-P1-05B: chunked part PUTs are addressable from the opaque handle +
    // part number, so each part runs on an independent clone with a shared
    // OAuth refresh guard and a bounded id_cache seed. Begin / commit /
    // abort stay on the primary.
    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        ProviderTransferExecutorKind::HttpClonePool
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        BOX_TRANSFER_MAX_SESSIONS
    }

    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(Box::new(self.clone_transfer_worker()))
    }

    // Shaped-graph multipart trait wiring (S2-T04).
    //
    // Box's chunked-upload-v2 is the most complex of the four S2 cloud
    // backends because:
    //   - The server returns the authoritative `part_size` in the session
    //     response. Our advertised hint is only a planning estimate; the
    //     runner uses it via `multipart_part_size` to size the graph, but
    //     `upload_part` MUST respect the server value for `Content-Range`
    //     math. We round-trip the server `part_size` through the handle.
    //   - Every chunk PUT requires a `Digest: sha=<base64-sha1-chunk>`
    //     header; the final `commit` POST requires the whole-file SHA-1
    //     in the same header plus a JSON body listing each part's
    //     `{part_id, offset, size, sha1}` receipt.
    //   - Box accepts parallel chunk PUTs as long as the byte ranges do
    //     not overlap, so `multipart_max_parallel = 4` is honest.
    //
    // Handle encoding stores `(session_id, upload_part_url, commit_url,
    // total, part, local_path)` so `complete_multipart_upload` can stream
    // the file from disk once to compute the whole-file SHA-1. Per-part
    // receipts are pushed through `UploadedPart.etag` as JSON, then
    // decoded and emitted in part-number order at commit time.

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
                "Box multipart upload requires non-zero total_size".to_string(),
            ));
        }
        // Box's commit body requires the whole-file SHA-1 in a `Digest`
        // header. We stream the file once at commit time, so the runner
        // MUST pin the local source path here.
        let local_source = local_source_path.ok_or_else(|| {
            ProviderError::Other(
                "Box multipart upload requires the local source path (runner did not supply one)"
                    .to_string(),
            )
        })?;
        let mut meta = self
            .open_chunked_upload_session(remote_path, total_size)
            .await?;
        meta.local_path = local_source.to_string();
        // The runner uses the advertised `multipart_part_size` (8 MiB) as
        // the per-part length; the Box session returns its own server-
        // decided `part_size`. They MUST match or upload_part calls will
        // overlap byte ranges. For files < 5 GiB Box returns 8 MiB so
        // this almost always matches; surface a typed error otherwise so
        // the runner aborts cleanly instead of producing corrupt commits.
        if meta.part != BOX_ADVERTISED_PART_SIZE {
            // `begin_multipart_upload` has not returned a handle yet, so the
            // graph runner cannot perform its normal abort. The primary must
            // clean up the already-created mismatched session here.
            self.abort_upload_session_best_effort(&meta.session_id)
                .await;
            return Err(ProviderError::TransferFailed(format!(
                "Box server returned part_size {} but the runner expects {}; \
                 cannot proceed without runner re-shaping (out-of-scope for S2)",
                meta.part, BOX_ADVERTISED_PART_SIZE
            )));
        }
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    async fn upload_part(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        data: Vec<u8>,
    ) -> Result<UploadedPart, ProviderError> {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        use sha1::{Digest, Sha1};

        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if part_number == 0 {
            return Err(ProviderError::Other(
                "Box upload_part requires 1-based part_number".to_string(),
            ));
        }
        if data.is_empty() {
            return Err(ProviderError::Other(
                "Box upload_part received empty data".to_string(),
            ));
        }
        let meta = BoxMultipartMeta::decode(&handle.upload_id)?;
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| ProviderError::Other("Box part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "Box part {} exceeds declared total: offset {} + len {} > total {}",
                part_number,
                offset,
                data.len(),
                meta.total
            )));
        }

        let chunk_sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            BASE64.encode(h.finalize())
        };
        let content_range = format!("bytes {}-{}/{}", offset, end - 1, meta.total);

        let token = self.get_token().await?;
        let resp = self
            .client
            .put(&meta.upload_part_url)
            .header(AUTHORIZATION, Self::bearer_header(&token)?)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Content-Range", &content_range)
            .header("Digest", format!("sha={}", chunk_sha1))
            .body(data)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let retry_header = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = resp.text().await.unwrap_or_default();
            let mut msg = format!(
                "Box upload_part {} failed (HTTP {}): {}",
                part_number,
                status,
                sanitize_api_error(&text)
            );
            if let Some(tail) = box_retry_marker_tail(status.as_u16(), retry_header.as_deref()) {
                msg.push_str(&tail);
            }
            return Err(ProviderError::TransferFailed(msg));
        }

        let part_resp: serde_json::Value = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        let part_field = part_resp.get("part").ok_or_else(|| {
            ProviderError::ParseError("Box upload_part response missing `part` field".to_string())
        })?;
        let part_id = part_field
            .get("part_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ProviderError::ParseError("Box upload_part response missing part.part_id".into())
            })?
            .to_string();
        let receipt = BoxPartReceipt {
            part_id,
            offset,
            size: end - offset,
            sha1: chunk_sha1,
        };
        Ok(UploadedPart {
            part_number,
            etag: serde_json::to_string(&receipt).expect("BoxPartReceipt always serialises"),
        })
    }

    async fn complete_multipart_upload(
        &mut self,
        handle: MultipartHandle,
        parts: Vec<UploadedPart>,
    ) -> Result<(), ProviderError> {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        use sha1::{Digest, Sha1};
        use tokio::io::AsyncReadExt;

        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let meta = BoxMultipartMeta::decode(&handle.upload_id)?;
        if meta.local_path.is_empty() {
            return Err(ProviderError::TransferFailed(
                "Box complete: local_path missing from multipart handle (was begin called via the trait?)"
                    .to_string(),
            ));
        }
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "Box complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }

        // Sort by part_number (the runner already does this but the trait
        // spec demands sorted parts, so defensive) and rebuild the Box
        // commit body shape `{parts: [{part_id, offset, size, sha1}, ...]}`.
        let mut sorted = parts;
        sorted.sort_by_key(|p| p.part_number);
        let mut commit_parts: Vec<serde_json::Value> = Vec::with_capacity(sorted.len());
        for part in &sorted {
            let receipt: BoxPartReceipt = serde_json::from_str(&part.etag).map_err(|e| {
                ProviderError::ParseError(format!(
                    "Box commit: cannot decode part {} receipt: {}",
                    part.part_number, e
                ))
            })?;
            commit_parts.push(serde_json::json!({
                "part_id": receipt.part_id,
                "offset": receipt.offset,
                "size": receipt.size,
                "sha1": receipt.sha1,
            }));
        }

        // Whole-file SHA-1: stream the local file once. The handle pinned
        // `local_path` at begin time; the file should not have changed
        // (the runner holds the transfer-core for the whole DAG).
        let mut file = tokio::fs::File::open(&meta.local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let mut hasher = Sha1::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = file.read(&mut buf).await.map_err(ProviderError::IoError)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let file_sha1 = BASE64.encode(hasher.finalize());

        let commit_body = serde_json::json!({ "parts": commit_parts });
        self.commit_upload_session(&meta.commit_url, &commit_body, &file_sha1)
            .await
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        // The helper has an explicit disconnected no-op and ignores auth or
        // transport failures so abort never masks the original failure.
        let meta = BoxMultipartMeta::decode(&handle.upload_id)?;
        self.abort_upload_session_best_effort(&meta.session_id)
            .await;
        Ok(())
    }
}

/// The error of a refused rename or move. Box answers a taken name with 409
/// `item_name_in_use`: that is AlreadyExists (the CLI's exit 9), the one sync
/// and `mkdir -p` handle.
fn rename_refused(body: &str, to: &str) -> ProviderError {
    if body.contains("item_name_in_use") {
        return ProviderError::AlreadyExists(to.to_string());
    }
    ProviderError::Other(format!("Rename failed: {}", body))
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn r47_review_box_stops_after_an_exact_encoded_match() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let encoded = crate::restricted_chars::encode_leaf(ProviderType::Box, "target:name");
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            let seen = seen.clone(); let encoded = encoded.clone();
            async move {
                let first = seen.fetch_add(1, Ordering::SeqCst) == 0;
                (if first { axum::http::StatusCode::OK } else { axum::http::StatusCode::FORBIDDEN },
                 axum::Json(serde_json::json!({"entries":[{"type":"folder","id":"target","name":encoded}],"offset":0,"limit":1,"total_count":99})))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let result = p.resolve_folder_id("/target:name").await;
        server.abort();
        assert_eq!(result.unwrap(), "target");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn probe_contract_box_uses_declared_offsets_even_with_short_pages() {
        for empty_first in [false, true] {
            let app = axum::Router::new().fallback(axum::routing::get(
                move |uri: axum::http::Uri| async move {
                    let offset: u64 = uri.query().unwrap_or("").split('&')
                        .find_map(|q| q.strip_prefix("offset=")).unwrap_or("0").parse().unwrap();
                    let entries = if offset == 2 {
                        serde_json::json!([{"type":"folder","id":"target","name":"target"}])
                    } else if offset == 0 && !empty_first {
                        serde_json::json!([{"type":"folder","id":"first","name":"first"}])
                    } else { serde_json::json!([]) };
                    axum::Json(serde_json::json!({"entries":entries,"offset":offset,"limit":2,"total_count":3}))
                }
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = fixture_connected();
            p.api_base_override = Some(format!("http://{addr}"));
            let outcome = p.resolve_folder_id("/target").await;
            server.abort();
            assert_eq!(outcome.unwrap(), "target");
        }
    }

    #[tokio::test]
    async fn probe_contract_box_searches_beyond_the_first_page() {
        let app = axum::Router::new().fallback(axum::routing::get(
            |uri: axum::http::Uri| async move {
                let second = uri.query().unwrap_or("").split('&').any(|q| q == "offset=1");
                let entries = if second {
                    serde_json::json!([{"type":"folder","id":"target","name":"target"}])
                } else {
                    serde_json::json!([{"type":"folder","id":"first","name":"first"}])
                };
                axum::Json(serde_json::json!({"entries":entries,"offset":if second {1} else {0},"limit":1,"total_count":2}))
            }
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let outcome = p.resolve_folder_id("/target").await;
        server.abort();
        assert_eq!(outcome.unwrap(), "target");
    }

    #[tokio::test]
    async fn probe_contract_box_preserves_ancestor_errors() {
        for status in [401, 403, 429, 500] {
            let app = axum::Router::new().fallback(axum::routing::get(move || async move {
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    axum::Json(serde_json::json!({"type":"error","code":"access_denied"})),
                )
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = fixture_connected();
            p.api_base_override = Some(format!("http://{addr}"));
            let outcome = p.exists("/parent/target").await;
            server.abort();
            assert!(
                matches!(outcome, Err(ref e) if !matches!(e, ProviderError::NotFound(_))),
                "HTTP {status} was not an absence: {outcome:?}"
            );
        }
    }

    use super::*;
    use secrecy::{ExposeSecret, SecretString};

    fn connect_account_for_test(provider: &mut BoxProvider, account_id: &str) {
        provider.connected = true;
        provider.apply_user_response(&serde_json::json!({
            "id": account_id,
            "login": "shared@example.test"
        }));
    }

    #[tokio::test]
    async fn box_identity_uses_user_id_and_resume_falls_back_to_login() {
        let mut provider = BoxProvider::new(demo_cfg());
        assert!(provider.sync_namespace_identity().is_none());

        connect_account_for_test(&mut provider, "user-a");
        let stable = serde_json::json!(["box", "user-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));
        assert!(!stable.contains("shared@example.test"));

        connect_account_for_test(&mut provider, "user-a");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));

        connect_account_for_test(&mut provider, "user-b");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        provider.apply_user_response(&serde_json::json!({
            "login": "fallback@example.test"
        }));
        assert!(provider.sync_namespace_identity().is_none());
        assert_eq!(
            provider.resume_account().as_deref(),
            Some("fallback@example.test")
        );

        provider.disconnect().await.unwrap();
        assert!(provider.account_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
    }

    #[tokio::test]
    async fn box_failed_reconnect_clears_identity_and_retry_uses_new_account() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(0usize));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            let seen = seen.clone();
            async move {
                let mut calls = seen.lock().unwrap();
                *calls += 1;
                match *calls {
                    1 => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"user-a","login":"shared@example.test"}"#,
                    ),
                    2 => (axum::http::StatusCode::UNAUTHORIZED, "expired"),
                    _ => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"user-b","login":"shared@example.test"}"#,
                    ),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = BoxProvider::new(demo_cfg());
        provider.api_base_override = Some(origin);
        provider.test_access_token = Some("token".into());

        provider.connect().await.unwrap();
        assert!(provider.sync_namespace_identity().is_some());
        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.resume_account().is_none());

        provider.connect().await.unwrap();
        server.abort();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(serde_json::json!(["box", "user-b"]).to_string().as_str())
        );
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
    }

    /// Box refuses a rename onto a taken name and its move has no overwrite, so
    /// there is no one-step replace. The answer is no, so the callers that need
    /// one (CLI `edit`, MCP `remote_edit`, the crypt marker paths) refuse before
    /// they write.
    #[tokio::test]
    async fn box_does_not_claim_an_atomic_replace() {
        let mut p = BoxProvider::new(demo_cfg());
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(!p.replace_sets_aside());
    }

    /// Box refuses a rename or move onto a taken name with 409
    /// `item_name_in_use`, which reached the caller as a generic error.
    #[test]
    fn a_taken_name_is_already_exists() {
        let taken = r#"{"type":"error","status":409,"code":"item_name_in_use","message":"Item with the same name already exists"}"#;
        assert!(matches!(
            rename_refused(taken, "/b.txt"),
            ProviderError::AlreadyExists(_)
        ));
        assert!(matches!(
            rename_refused("{}", "/b.txt"),
            ProviderError::Other(_)
        ));
    }

    #[test]
    fn normalize_path_ensures_leading_slash_and_trims_trailing() {
        assert_eq!(BoxProvider::normalize_path(""), "/");
        assert_eq!(BoxProvider::normalize_path("/"), "/");
        assert_eq!(BoxProvider::normalize_path("foo"), "/foo");
        assert_eq!(BoxProvider::normalize_path("/foo"), "/foo");
        assert_eq!(BoxProvider::normalize_path("/foo/"), "/foo");
        assert_eq!(BoxProvider::normalize_path("/a/b/c/"), "/a/b/c");
    }

    #[test]
    fn normalize_path_preserves_single_root_slash() {
        assert_eq!(BoxProvider::normalize_path("/"), "/");
        // pure root never gets trimmed into empty
        let r = BoxProvider::normalize_path("/");
        assert_eq!(r, "/");
    }

    #[test]
    fn bearer_header_builds_valid_authorization_header() {
        let token = SecretString::from("abc.def.ghi".to_string());
        let header = BoxProvider::bearer_header(&token).unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer abc.def.ghi");
        // input token still accessible after use (secrecy doesn't consume it)
        assert_eq!(token.expose_secret(), "abc.def.ghi");
    }

    #[test]
    fn bearer_header_rejects_control_chars_in_token() {
        let bad_token = SecretString::from("bad\ntoken".to_string());
        assert!(BoxProvider::bearer_header(&bad_token).is_err());
    }

    // T-DEBT-05 S1-T02e: Box rate-limit detection + marker emission.

    #[test]
    fn box_is_rate_limited_recognises_429_and_503() {
        assert!(box_is_rate_limited(429));
        assert!(box_is_rate_limited(503));
        assert!(!box_is_rate_limited(500));
        assert!(!box_is_rate_limited(404));
        assert!(!box_is_rate_limited(200));
    }

    #[test]
    fn box_retry_marker_tail_emits_marker_on_429_with_header() {
        let tail = box_retry_marker_tail(429, Some("30")).expect("rate-limited + valid hint");
        assert!(tail.contains("retry-after-secs=30"));
    }

    #[test]
    fn box_retry_marker_tail_emits_marker_on_503_with_header() {
        let tail = box_retry_marker_tail(503, Some("120")).expect("503 maintenance");
        assert!(tail.contains("retry-after-secs=120"));
    }

    #[test]
    fn box_retry_marker_tail_returns_none_when_not_rate_limited() {
        assert_eq!(box_retry_marker_tail(500, Some("30")), None);
        assert_eq!(box_retry_marker_tail(404, Some("30")), None);
    }

    #[test]
    fn box_retry_marker_tail_returns_none_without_header() {
        assert_eq!(box_retry_marker_tail(429, None), None);
        assert_eq!(box_retry_marker_tail(429, Some("")), None);
        assert_eq!(box_retry_marker_tail(429, Some("abc")), None);
    }

    // ---------------------------------------------------------------------
    // S2-T04 multipart trait wiring
    // ---------------------------------------------------------------------

    #[test]
    fn box_meta_roundtrip_preserves_session_urls_and_local_path() {
        let meta = BoxMultipartMeta {
            session_id: "F971964745A5CD0C001BB7CE".to_string(),
            upload_part_url:
                "https://upload.box.com/api/2.0/files/upload_sessions/F971964745A5CD0C001BB7CE"
                    .to_string(),
            commit_url:
                "https://upload.box.com/api/2.0/files/upload_sessions/F971964745A5CD0C001BB7CE/commit"
                    .to_string(),
            total: 104_857_600,
            part: 8_388_608,
            local_path: "/tmp/box-test.bin".to_string(),
        };
        let encoded = meta.encode();
        let decoded = BoxMultipartMeta::decode(&encoded).expect("decode");
        assert_eq!(decoded, meta);
    }

    #[test]
    fn box_meta_decode_rejects_garbage() {
        assert!(matches!(
            BoxMultipartMeta::decode("not json").unwrap_err(),
            ProviderError::Other(_)
        ));
    }

    #[test]
    fn box_part_receipt_roundtrip_into_uploaded_part_etag() {
        let receipt = BoxPartReceipt {
            part_id: "8F0966B1".to_string(),
            offset: 16_777_216,
            size: 8_388_608,
            sha1: "abcdef==".to_string(),
        };
        let encoded = serde_json::to_string(&receipt).expect("serialise");
        let decoded: BoxPartReceipt = serde_json::from_str(&encoded).expect("deserialise");
        assert_eq!(decoded, receipt);
    }

    #[test]
    fn box_offset_math_walks_part_sequence_to_total_minus_one() {
        // Box's session-decided `part_size` is whatever the server returns
        // (typically 8 MiB for files in the 20 MiB–5 GiB range). Sanity:
        // every part_number from 1..=ceil(total/part) produces a valid
        // offset inside [0, total) and the last byte equals total-1.
        let total: u64 = 100 * 1024 * 1024;
        let part: u64 = 8 * 1024 * 1024;
        let parts = total.div_ceil(part);
        let mut last_end: i128 = -1;
        for pn in 1..=parts {
            let offset = (pn - 1) * part;
            assert!(offset < total);
            let len = part.min(total - offset);
            let end = offset + len - 1;
            assert!(offset as i128 > last_end);
            last_end = end as i128;
        }
        assert_eq!(last_end as u64, total - 1);
    }

    // ---- DAG-P1-05B: HttpClonePool worker promotion ----

    fn demo_cfg() -> BoxConfig {
        BoxConfig::new("client-id", "client-secret")
    }

    /// Upload a 300 KB file through `files/content` to a local fixture
    /// answering `status`; returns the outcome and the progress updates.
    async fn small_upload_against_fixture(
        status: u16,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![Route::post("/files/content", status, "{}")]).await;
        let mut provider = fixture_connected();
        provider.upload_base_override = Some(base);
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// #368: the multipart upload, every file up to 50 MB, was read whole
    /// into memory and reported only the total after Box's answer. It now
    /// streams from disk, the bar follows the bytes going out and reaches 100
    /// only on success.
    #[tokio::test]
    async fn small_upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) = small_upload_against_fixture(201).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) = small_upload_against_fixture(500).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    /// A Box double holding `/a.txt` (77) whose shared-link `PUT` answers
    /// `status` and `link` (the `shared_link` value); every `PUT` body is
    /// recorded.
    async fn box_sharing(
        status: u16,
        link: serde_json::Value,
    ) -> (
        BoxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        box_sharing_over(serde_json::Value::Null, status, link).await
    }

    /// `box_sharing` for a file whose shared link is `before` (`null`: none)
    /// when it is read, with etag `2`.
    async fn box_sharing_over(
        before: serde_json::Value,
        status: u16,
        link: serde_json::Value,
    ) -> (
        BoxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        box_sharing_over_etag(before, serde_json::json!("2"), status, link).await
    }

    /// `box_sharing_over` with the file's etag as read (`null`: none).
    async fn box_sharing_over_etag(
        before: serde_json::Value,
        etag: serde_json::Value,
        status: u16,
        link: serde_json::Value,
    ) -> (
        BoxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let puts: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let seen = Arc::clone(&puts);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  body: String| {
                let seen = Arc::clone(&seen);
                let link = link.clone();
                let before = before.clone();
                let etag = etag.clone();
                async move {
                    use axum::response::IntoResponse;
                    match (method.as_str(), uri.path()) {
                        ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                            "entries": [{"type": "file", "id": "77", "name": "a.txt"}],
                            "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response(),
                        ("GET", "/files/77") => {
                            axum::Json(serde_json::json!({"shared_link": before, "etag": etag}))
                                .into_response()
                        }
                        ("PUT", "/files/77") => {
                            let mut sent: serde_json::Value = serde_json::from_str(&body).unwrap();
                            let removal = sent["shared_link"].is_null();
                            if let Some(etag) = headers.get("if-match") {
                                sent["if_match"] = serde_json::json!(etag.to_str().unwrap());
                            }
                            seen.lock().unwrap().push(sent);
                            if removal {
                                return axum::Json(serde_json::json!({"shared_link": null}))
                                    .into_response();
                            }
                            let status = axum::http::StatusCode::from_u16(status).unwrap();
                            match link {
                                link if status.as_u16() < 300 => (
                                    status,
                                    axum::Json(
                                        serde_json::json!({"shared_link": link, "etag": "3"}),
                                    ),
                                )
                                    .into_response(),
                                // An error body given as a string goes out as
                                // written, its escapes kept.
                                serde_json::Value::String(raw) => (
                                    status,
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    raw,
                                )
                                    .into_response(),
                                other => (status, axum::Json(other)).into_response(),
                            }
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, puts)
    }

    /// A shared link is handed out only with the restrictions asked for,
    /// Box's refusal reaches the user, and a revoke Box refuses is an error:
    /// it was reported done while the link stayed open.
    #[tokio::test]
    async fn a_box_link_carries_what_was_asked_or_is_not_handed_out() {
        let password = ShareLinkOptions {
            password: Some("pw".into()),
            ..Default::default()
        };
        // Box answers with a link that has no password: it is removed again.
        let (mut p, puts) =
            box_sharing(200, serde_json::json!({"url": "https://app.box.com/s/x"})).await;
        let err = p
            .create_share_link("/a.txt", password.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without the password"), "{err}");
        let sent = puts.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0]["shared_link"]["password"], "pw");
        assert!(sent[1]["shared_link"].is_null());
        // Removed only while the file is as Box returned it.
        assert_eq!(sent[1]["if_match"], "3");
        // The same for an expiry.
        let (mut p, _) =
            box_sharing(200, serde_json::json!({"url": "https://app.box.com/s/x"})).await;
        let expiring = ShareLinkOptions {
            expires_in_secs: Some(3600),
            ..Default::default()
        };
        let err = p
            .create_share_link("/a.txt", expiring.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without the expiry"), "{err}");
        // An expiry later than the one asked for is not the one asked for.
        let (mut p, _) = box_sharing(
            200,
            serde_json::json!({"url": "https://app.box.com/s/x", "unshared_at": "2099-01-01T00:00:00Z"}),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", expiring.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without the expiry"), "{err}");
        let within = (chrono::Utc::now() + chrono::Duration::seconds(1800))
            .with_timezone(&chrono::FixedOffset::west_opt(8 * 3600).unwrap())
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        // The restrictions applied: the link and its real expiry.
        let (mut p, _) = box_sharing(
            200,
            serde_json::json!({"url": "https://app.box.com/s/y", "is_password_enabled": true,
                "unshared_at": within, "effective_permission": "can_download"}),
        )
        .await;
        let both = ShareLinkOptions {
            expires_in_secs: Some(3600),
            password: Some("pw".into()),
            ..Default::default()
        };
        let made = p.create_share_link("/a.txt", both).await.unwrap();
        assert_eq!(made.url, "https://app.box.com/s/y");
        assert_eq!(made.expires_at.as_deref(), Some(within.as_str()));
        // Box's own refusal is the error, not a generic one. Box repeats the
        // refused password, here with JSON's optional `\/`: the error shows
        // Box's code and the refused parameter's name, never its text.
        let (mut p, _) = box_sharing(
            403,
            serde_json::Value::String(
                r#"{"type": "error", "status": 403, "code": "forbidden",
                "context_info": {"errors": [{"reason": "invalid_parameter", "name": "password",
                    "message": "Invalid value 'a\/b-long-secret'."}]}}"#
                    .into(),
            ),
        )
        .await;
        let long = ShareLinkOptions {
            password: Some("a/b-long-secret".into()),
            ..Default::default()
        };
        let err = p.create_share_link("/a.txt", long).await.unwrap_err();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        assert!(err.to_string().contains("invalid_parameter"), "{err}");
        assert!(!err.to_string().contains("long-secret"), "{err}");
        let (mut p, _) = box_sharing(
            403,
            serde_json::json!({"type": "error", "status": 403, "code": "forbidden",
                "context_info": {"errors": [{"reason": "invalid_parameter", "name": "password",
                    "message": "Invalid value 'pw'."}]}}),
        )
        .await;
        let err = p.create_share_link("/a.txt", password).await.unwrap_err();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        assert!(err.to_string().contains("invalid_parameter"), "{err}");
        assert!(!err.to_string().contains("'pw'"), "{err}");
        // A refused revoke is an error.
        let app = axum::Router::new().fallback(axum::routing::any(
            |method: axum::http::Method, uri: axum::http::Uri| async move {
                use axum::response::IntoResponse;
                match (method.as_str(), uri.path()) {
                    ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                        "entries": [{"type": "file", "id": "77", "name": "a.txt"}],
                        "offset": 0, "limit": 1000, "total_count": 1
                    }))
                    .into_response(),
                    // The refusal repeats the live link's URL.
                    _ => (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({"type": "error", "code": "access_denied",
                            "message": "Cannot remove https://app.box.com/s/livelinkkey99"})),
                    )
                        .into_response(),
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let err = p.remove_share_link("/a.txt").await.unwrap_err();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        assert!(err.to_string().contains("access_denied"), "{err}");
        assert!(!err.to_string().contains("livelinkkey99"), "{err}");
        // A code Box does not document is not shown, whatever its shape.
        let app = axum::Router::new().fallback(axum::routing::any(
            |method: axum::http::Method, uri: axum::http::Uri| async move {
                use axum::response::IntoResponse;
                match (method.as_str(), uri.path()) {
                    ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                        "entries": [{"type": "file", "id": "77", "name": "a.txt"}],
                        "offset": 0, "limit": 1000, "total_count": 1
                    }))
                    .into_response(),
                    _ => (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(
                            serde_json::json!({"type": "error", "code": "livelinkkeysecret"}),
                        ),
                    )
                        .into_response(),
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let err = p.remove_share_link("/a.txt").await.unwrap_err();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        assert!(!err.to_string().contains("livelinkkeysecret"), "{err}");
    }

    /// A refused shared-link request shows no link URL Box repeats in its
    /// reply, whichever link it is: the one the file had, its
    /// `download_url` or `vanity_url`, or one another client set after the
    /// file was read, which nothing here could know to hold back. Only
    /// Box's documented code and reason and the name of a parameter sent are
    /// shown.
    #[tokio::test]
    async fn a_refused_box_link_request_shows_no_link_url() {
        let open_link = |url: &str| {
            serde_json::json!({
                "url": url,
                "download_url": "https://app.box.com/shared/static/secretstaticfile.pdf",
                "vanity_url": "https://acme.app.box.com/v/secretvanity",
                "effective_access": "open",
                "effective_permission": "can_download",
                "is_password_enabled": false
            })
        };
        // The link the file had, its static download URL and its vanity URL.
        let (mut p, _puts) = box_sharing_over(
            open_link("https://app.box.com/s/existinglivelink"),
            403,
            serde_json::json!({"type": "error", "code": "access_denied_insufficient_permissions",
                "message": "no change to https://app.box.com/s/existinglivelink, \
                    https://app.box.com/shared/static/secretstaticfile.pdf or \
                    https://acme.app.box.com/v/secretvanity"}),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        let shown = err.to_string();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        assert!(
            shown.contains("access_denied_insufficient_permissions"),
            "{shown}"
        );
        for secret in [
            "existinglivelink",
            "secretstaticfile",
            "secretvanity",
            "box.com",
        ] {
            assert!(!shown.contains(secret), "{secret}: {shown}");
        }
        // No link when the file was read: another client's link, set before
        // the guarded PUT, comes back in the refusal.
        let (mut p, _puts) = box_sharing(
            412,
            serde_json::json!({"type": "error", "code": "precondition_failed",
                "message": "conflict with https://app.box.com/s/racedlivelink999",
                "context_info": {"errors": [{"reason": "racedlivelink999", "name": "password",
                    "message": "https://app.box.com/s/racedlivelink999"}]}}),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        let shown = err.to_string();
        assert!(
            shown.contains("412") && shown.contains("precondition_failed"),
            "{shown}"
        );
        assert!(!shown.contains("racedlivelink999"), "{shown}");
        // A documented reason is shown with the name of a parameter sent, and
        // a name that is not one is not.
        let (mut p, _puts) = box_sharing(
            400,
            serde_json::json!({"type": "error", "code": "bad_request",
                "context_info": {"errors": [
                    {"reason": "invalid_parameter", "name": "unshared_at", "message": "x"},
                    {"reason": "missing_parameter", "name": "livelinksecretname"}]}}),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        let shown = err.to_string();
        assert!(
            shown.ends_with("(bad_request, invalid_parameter: unshared_at, missing_parameter)"),
            "{shown}"
        );
        // A numeric password Box repeats, as text, as a quoted number or as
        // a bare JSON number, is not shown in any of those spellings.
        let (mut p, _puts) = box_sharing(
            400,
            serde_json::json!({"type": "error", "code": "bad_request",
                "message": "password 20261201 is too weak",
                "context_info": {"errors": [
                    {"reason": "invalid_parameter", "name": "password", "message": "20261201"},
                    {"reason": "invalid_parameter", "name": "password", "value": 20261201}]}}),
        )
        .await;
        let err = p
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    password: Some("20261201".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        let shown = err.to_string();
        assert!(
            shown.contains("bad_request") && shown.contains("invalid_parameter: password"),
            "{shown}"
        );
        assert!(!shown.contains("20261201"), "{shown}");
        // Listing the file's link: a refused lookup is typed by its status
        // and shows no URL either.
        let app = axum::Router::new().fallback(axum::routing::any(
            |method: axum::http::Method, uri: axum::http::Uri| async move {
                use axum::response::IntoResponse;
                match (method.as_str(), uri.path()) {
                    ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                        "entries": [{"type": "file", "id": "77", "name": "a.txt"}],
                        "offset": 0, "limit": 1000, "total_count": 1
                    }))
                    .into_response(),
                    _ => (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({"type": "error", "code": "access_denied",
                            "message": "denied for https://app.box.com/s/listlivelink77"})),
                    )
                        .into_response(),
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let err = p.list_share_links("/a.txt").await.unwrap_err();
        let shown = err.to_string();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        assert!(shown.contains("access_denied"), "{shown}");
        assert!(!shown.contains("listlivelink77"), "{shown}");
    }

    /// What Box states of the link decides: an expiry already past opens
    /// nothing, edit access is handed out only when Box states it, and a
    /// link recipients can edit is no view link. A link the file had before
    /// is left to its recipients when it comes back without what was asked:
    /// the create PUT updated it, under the etag read first.
    #[tokio::test]
    async fn a_box_link_is_handed_out_only_as_box_states_it() {
        let expiring = ShareLinkOptions {
            expires_in_secs: Some(3600),
            ..Default::default()
        };
        let past = (chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc3339();
        let (mut p, puts) = box_sharing(
            200,
            serde_json::json!({"url": "https://app.box.com/s/x", "unshared_at": past}),
        )
        .await;
        let err = p.create_share_link("/a.txt", expiring).await.unwrap_err();
        assert!(err.to_string().contains("without the expiry"), "{err}");
        assert!(puts.lock().unwrap()[1]["shared_link"].is_null());

        let edit = ShareLinkOptions {
            permissions: Some("edit".into()),
            ..Default::default()
        };
        for (role, handed_out) in [("can_download", false), ("can_edit", true)] {
            let (mut p, puts) = box_sharing(
                200,
                serde_json::json!({"url": "https://app.box.com/s/x", "effective_permission": role}),
            )
            .await;
            let made = p.create_share_link("/a.txt", edit.clone()).await;
            assert_eq!(made.is_ok(), handed_out, "{role}: {made:?}");
            if !handed_out {
                assert!(
                    made.unwrap_err()
                        .to_string()
                        .contains("without edit access"),
                    "{role}"
                );
                assert!(puts.lock().unwrap()[1]["shared_link"].is_null());
            }
        }
        let (mut p, _) = box_sharing(
            200,
            serde_json::json!({"url": "https://app.box.com/s/x", "effective_permission": "can_edit"}),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("view-only access"), "{err}");

        // The file's link before the PUT: it comes back without the
        // password, and nothing removes it.
        let (mut p, puts) = box_sharing_over(
            serde_json::json!({"url": "https://app.box.com/s/x", "effective_access": "open",
                "effective_permission": "can_download", "is_password_enabled": false}),
            200,
            serde_json::json!({"url": "https://app.box.com/s/x"}),
        )
        .await;
        let err = p
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    password: Some("pw".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("left in place"), "{err}");
        let sent = puts.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "no removal: {sent:?}");
        assert_eq!(sent[0]["if_match"], "2", "{sent:?}");

        // No etag for the file: no PUT goes out unguarded.
        let (mut p, puts) = box_sharing_over_etag(
            serde_json::Value::Null,
            serde_json::Value::Null,
            200,
            serde_json::json!({"url": "https://app.box.com/s/x", "effective_permission": "can_download"}),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no etag"), "{err}");
        assert!(puts.lock().unwrap().is_empty(), "nothing written");
        // A view link whose role Box leaves out, or names otherwise, is not
        // confirmed; a stated download or preview role is.
        for (role, handed_out) in [
            (serde_json::Value::Null, false),
            (serde_json::json!("can_teleport"), false),
            (serde_json::json!("can_download"), true),
            (serde_json::json!("can_preview"), true),
        ] {
            let (mut p, _) = box_sharing(
                200,
                serde_json::json!({"url": "https://app.box.com/s/x", "effective_permission": role}),
            )
            .await;
            let made = p
                .create_share_link("/a.txt", ShareLinkOptions::default())
                .await;
            assert_eq!(made.is_ok(), handed_out, "{role}: {made:?}");
        }

        // What the existing link shows decides before anything is written:
        // a link limited to the company is not widened to open, an edit
        // link is no view link, and a new password on a link that has one
        // could not be confirmed.
        let default = ShareLinkOptions::default();
        let password = ShareLinkOptions {
            password: Some("pw".into()),
            ..Default::default()
        };
        for (existing, ask, why) in [
            (
                serde_json::json!({"url": "https://app.box.com/s/x", "effective_access": "company",
                    "effective_permission": "can_download", "is_password_enabled": false}),
                &default,
                "does not widen it",
            ),
            (
                serde_json::json!({"url": "https://app.box.com/s/x", "effective_access": "open",
                    "effective_permission": "can_edit", "is_password_enabled": false}),
                &default,
                "no view link",
            ),
            (
                serde_json::json!({"url": "https://app.box.com/s/x", "effective_access": "open",
                    "effective_permission": "can_download", "is_password_enabled": true}),
                &password,
                "has a password already",
            ),
        ] {
            let (mut p, puts) = box_sharing_over(
                existing,
                200,
                serde_json::json!({"url": "https://app.box.com/s/x"}),
            )
            .await;
            let err = p
                .create_share_link("/a.txt", ask.clone())
                .await
                .unwrap_err();
            assert!(err.to_string().contains(why), "{why}: {err}");
            assert!(puts.lock().unwrap().is_empty(), "{why}: nothing written");
        }
    }

    /// Box declares the etag optional. A link made without what was asked
    /// is removed only under the etag of the create answer itself: an etag
    /// read later would already cover a change another client made in
    /// between (even to this same link's password or access), and the
    /// removal would take that away. Without one in the answer nothing is
    /// removed and the error says to revoke it in Box.
    #[tokio::test]
    async fn a_box_cleanup_removes_only_under_the_create_answers_etag() {
        use std::sync::{Arc, Mutex};
        // (etag of the create answer, link the file shows when read again,
        // its etag then, the etag a removal goes under)
        for (created, current, etag, removed_under) in [
            (Some("4"), "https://app.box.com/s/x", Some("5"), Some("4")),
            (None, "https://app.box.com/s/x", Some("5"), None),
            (None, "https://app.box.com/s/other", Some("6"), None),
            (None, "https://app.box.com/s/x", None, None),
        ] {
            // Each PUT body, with its `If-Match`.
            type Puts = Arc<Mutex<Vec<(serde_json::Value, Option<String>)>>>;
            let puts: Puts = Arc::default();
            let seen = Arc::clone(&puts);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method,
                      uri: axum::http::Uri,
                      headers: axum::http::HeaderMap,
                      body: String| {
                    let seen = Arc::clone(&seen);
                    async move {
                        use axum::response::IntoResponse;
                        match (method.as_str(), uri.path()) {
                            ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                                "entries": [{"type": "file", "id": "77", "name": "a.txt"}],
                                "offset": 0, "limit": 1000, "total_count": 1
                            }))
                            .into_response(),
                            // No link before the create PUT; `current`
                            // when read again after it.
                            ("GET", "/files/77") if seen.lock().unwrap().is_empty() => {
                                axum::Json(serde_json::json!({"shared_link": null, "etag": "1"}))
                                    .into_response()
                            }
                            ("GET", "/files/77") => axum::Json(serde_json::json!({
                                "shared_link": {"url": current}, "etag": etag
                            }))
                            .into_response(),
                            ("PUT", "/files/77") => {
                                let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
                                let if_match = headers
                                    .get("if-match")
                                    .map(|v| v.to_str().unwrap().to_string());
                                let removal = sent["shared_link"].is_null();
                                seen.lock().unwrap().push((sent, if_match));
                                if removal {
                                    return axum::Json(serde_json::json!({"shared_link": null}))
                                        .into_response();
                                }
                                // A link without the password asked for,
                                // under the etag `created`.
                                axum::Json(serde_json::json!({
                                    "shared_link": {"url": "https://app.box.com/s/x"},
                                    "etag": created
                                }))
                                .into_response()
                            }
                            _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut p = fixture_connected();
            p.api_base_override = Some(format!("http://{addr}"));
            let err = p
                .create_share_link(
                    "/a.txt",
                    ShareLinkOptions {
                        password: Some("pw".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            let sent = puts.lock().unwrap().clone();
            let removals: Vec<_> = sent
                .iter()
                .filter(|(body, _)| body["shared_link"].is_null())
                .collect();
            assert!(
                removals.iter().all(|(_, if_match)| if_match.is_some()),
                "{current} {etag:?}: a removal without If-Match: {sent:?}"
            );
            match removed_under {
                Some(tag) => {
                    assert_eq!(removals.len(), 1, "{sent:?}");
                    assert_eq!(removals[0].1.as_deref(), Some(tag));
                    assert!(err.to_string().contains("removed again"), "{err}");
                }
                None => {
                    assert!(removals.is_empty(), "{current} {etag:?}: {sent:?}");
                    assert!(err.to_string().contains("revoke it in Box"), "{err}");
                }
            }
        }
    }

    fn fixture_connected() -> BoxProvider {
        let mut p = BoxProvider::connected_for_test(demo_cfg());
        p.test_access_token = Some("fixture-token".to_string());
        p
    }

    /// A Box double for the cache tests: `/docs` is folder NEW now, holding
    /// `a.txt` (77) and folder `sub` (SUB, holding `a.txt`, 88); OLD is the folder once cached as `/docs`, moved to
    /// `/archive/docs`, holding another `a.txt` (66). Every request is
    /// recorded as `METHOD /path`.
    async fn box_with_a_moved_folder(
    ) -> (BoxProvider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let seen = Arc::clone(&seen);
                async move {
                    use axum::response::IntoResponse;
                    seen.lock()
                        .unwrap()
                        .push(format!("{method} {}", uri.path()));
                    let items = |entries: serde_json::Value| {
                        axum::Json(serde_json::json!({
                            "entries": entries, "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response()
                    };
                    let located = |crumbs: serde_json::Value| {
                        axum::Json(serde_json::json!({
                            "type": "folder", "name": "docs",
                            "path_collection": {"total_count": 1, "entries": crumbs}
                        }))
                        .into_response()
                    };
                    match (method.as_str(), uri.path()) {
                        ("GET", "/folders/0/items") => items(
                            serde_json::json!([{"type": "folder", "id": "NEW", "name": "docs"}]),
                        ),
                        ("GET", "/folders/NEW") => located(
                            serde_json::json!([{"type": "folder", "id": "0", "name": "All Files"}]),
                        ),
                        ("GET", "/folders/OLD") => located(serde_json::json!([
                            {"type": "folder", "id": "0", "name": "All Files"},
                            {"type": "folder", "id": "ARC", "name": "archive"}
                        ])),
                        ("GET", "/folders/NEW/items") => items(serde_json::json!([
                            {"type": "file", "id": "77", "name": "a.txt"},
                            {"type": "folder", "id": "SUB", "name": "sub"}
                        ])),
                        ("GET", "/folders/SUB/items") => items(
                            serde_json::json!([{"type": "file", "id": "88", "name": "a.txt"}]),
                        ),
                        ("GET", "/files/88/content") => "in sub".into_response(),
                        ("GET", "/folders/OLD/items") => items(
                            serde_json::json!([{"type": "file", "id": "66", "name": "a.txt"}]),
                        ),
                        ("GET", "/files/77/content") => "new".into_response(),
                        ("GET", "/files/66/content") => "moved".into_response(),
                        ("DELETE", "/files/77") | ("DELETE", "/files/66") => {
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, calls)
    }

    /// The current folder `/docs` moved away (OLD, now `/archive/docs`) and
    /// another took its path (NEW): a listing of `.` lists the folder at the
    /// path now, never the one the id stored at `cd` names.
    #[tokio::test]
    async fn a_listing_of_the_current_folder_follows_its_path_not_its_stored_id() {
        let (mut provider, calls) = box_with_a_moved_folder().await;
        provider.current_path = "/docs".to_string();
        provider.current_folder_id = "OLD".to_string();
        provider.id_cache.insert("/docs".into(), "OLD".into());
        let names: Vec<String> = provider
            .list(".")
            .await
            .expect("listed")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["a.txt", "sub"]);
        let calls = calls.lock().unwrap();
        assert!(
            !calls.iter().any(|c| c == "GET /folders/OLD/items"),
            "{calls:?}"
        );
    }

    /// `/docs` cached, then moved away by another client and
    /// made again under the same name. A download or a delete of
    /// `/docs/a.txt` acts on the file at that path now, never on the one in
    /// the moved folder.
    #[tokio::test]
    async fn a_folder_moved_after_caching_is_never_acted_in() {
        let (mut provider, calls) = box_with_a_moved_folder().await;
        provider.id_cache.insert("/docs".into(), "OLD".into());
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download("/docs/a.txt", local.to_str().unwrap(), None)
            .await
            .expect("the file at the path is read");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "new");
        provider.id_cache.insert("/docs".into(), "OLD".into());
        provider
            .delete("/docs/a.txt")
            .await
            .expect("the file at the path is deleted");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().any(|c| c == "DELETE /files/77"), "{calls:?}");
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("/OLD/") || c.contains("/66")),
            "the moved folder was acted in: {calls:?}"
        );
    }

    /// Only the folder made again under the name holds `sub`: the cached
    /// `/docs` is confirmed before `sub` is looked up in it, so the moved
    /// folder's missing `sub` is never read as the path not being there.
    #[tokio::test]
    async fn a_cached_folder_is_confirmed_before_anything_below_it_is_looked_up() {
        let (mut provider, calls) = box_with_a_moved_folder().await;
        provider.id_cache.insert("/docs".into(), "OLD".into());
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download("/docs/sub/a.txt", local.to_str().unwrap(), None)
            .await
            .expect("the file under the folder at the path is read");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "in sub");
        let calls = calls.lock().unwrap();
        assert!(
            !calls.iter().any(|c| c.contains("/OLD/")),
            "the moved folder was looked in: {calls:?}"
        );
    }

    /// A cache that is still right costs one request, the folder's path,
    /// and no walk from the root.
    #[tokio::test]
    async fn a_cached_folder_still_in_place_costs_one_request() {
        let (mut provider, calls) = box_with_a_moved_folder().await;
        provider.id_cache.insert("/docs".into(), "NEW".into());
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download("/docs/a.txt", local.to_str().unwrap(), None)
            .await
            .expect("download");
        let calls = calls.lock().unwrap();
        assert_eq!(
            *calls,
            [
                "GET /folders/NEW",
                "GET /folders/NEW/items",
                "GET /files/77/content"
            ]
        );
    }

    /// D1: a folder id cached before another client moved the folder away
    /// (and made a new one under its name) is not trusted by a version
    /// action: the path is walked again from the root, so the file now at
    /// the path is the one listed and read, and the moved folder is never
    /// asked.
    #[tokio::test]
    async fn a_version_action_walks_again_past_a_folder_moved_after_caching() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let seen = Arc::clone(&seen);
                async move {
                    use axum::response::IntoResponse;
                    seen.lock()
                        .unwrap()
                        .push(format!("{method} {}", uri.path()));
                    let items = |entries: serde_json::Value| {
                        axum::Json(serde_json::json!({
                            "entries": entries, "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response()
                    };
                    let file = |id: &str, size: u64| {
                        axum::Json(serde_json::json!({
                            "type": "file", "id": id, "name": "a.txt", "size": size,
                            "modified_at": "2026-01-05T00:00:00Z",
                            "file_version": {"type": "file_version", "id": format!("v{id}")}
                        }))
                        .into_response()
                    };
                    match (method.as_str(), uri.path()) {
                        ("GET", "/folders/0/items") => items(
                            serde_json::json!([{"type": "folder", "id": "NEW", "name": "docs"}]),
                        ),
                        ("GET", "/folders/NEW/items") => items(serde_json::json!([
                            {"type": "file", "id": "77", "name": "a.txt"},
                            {"type": "folder", "id": "SUB", "name": "sub"}
                        ])),
                        ("GET", "/folders/SUB/items") => items(
                            serde_json::json!([{"type": "file", "id": "88", "name": "a.txt"}]),
                        ),
                        ("GET", "/files/88/content") => "in sub".into_response(),
                        ("GET", "/folders/OLD/items") => items(
                            serde_json::json!([{"type": "file", "id": "66", "name": "a.txt"}]),
                        ),
                        ("GET", "/files/77/versions") | ("GET", "/files/66/versions") => {
                            axum::Json(serde_json::json!({
                                "entries": [], "offset": 0, "limit": 1000, "total_count": 0
                            }))
                            .into_response()
                        }
                        ("GET", "/files/77") => file("77", 3),
                        ("GET", "/files/66") => file("66", 5),
                        ("GET", "/files/77/content") => "new".into_response(),
                        ("GET", "/files/66/content") => "moved".into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));

        provider.id_cache.insert("/docs".into(), "OLD".into());
        let versions = provider
            .list_versions("/docs/a.txt")
            .await
            .expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(
            ids,
            ["77.763737:current"],
            "the file at the path now is listed"
        );

        provider.id_cache.insert("/docs".into(), "OLD".into());
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download_version("/docs/a.txt", "77.763737:current", local.to_str().unwrap())
            .await
            .expect("the file at the path is read");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "new");
        let calls = calls.lock().unwrap();
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("/OLD/") || c.contains("/66")),
            "the moved folder was asked: {calls:?}"
        );
    }

    /// The current row is bound to the `file_version` its listing saw: an
    /// unchanged file downloads by it, a write before its download or during
    /// its body saves nothing and leaves the destination as it was, and the
    /// row is never restored.
    #[tokio::test]
    async fn a_box_current_row_written_after_its_listing_saves_nothing() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let written = Arc::new(AtomicBool::new(false));
        let write_during_body = Arc::new(AtomicBool::new(false));
        let (seen, w, during) = (
            Arc::clone(&calls),
            Arc::clone(&written),
            Arc::clone(&write_during_body),
        );
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (seen, w, during) = (Arc::clone(&seen), Arc::clone(&w), Arc::clone(&during));
                async move {
                    use axum::response::IntoResponse;
                    seen.lock()
                        .unwrap()
                        .push(format!("{method} {}", uri.path()));
                    let version = if w.load(Ordering::SeqCst) { "v2" } else { "v1" };
                    match (method.as_str(), uri.path()) {
                        ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                            "entries": [{"type": "file", "id": "55", "name": "a.txt"}],
                            "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response(),
                        ("GET", "/files/55/versions") => axum::Json(serde_json::json!({
                            "entries": [], "offset": 0, "limit": 1000, "total_count": 0
                        }))
                        .into_response(),
                        ("GET", "/files/55") => axum::Json(serde_json::json!({
                            "type": "file", "id": "55", "name": "a.txt", "size": 4,
                            "modified_at": "2026-01-05T00:00:00Z",
                            "file_version": {"type": "file_version", "id": version}
                        }))
                        .into_response(),
                        ("GET", "/files/55/content") => {
                            if during.load(Ordering::SeqCst) {
                                w.store(true, Ordering::SeqCst);
                            }
                            "live".into_response()
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.txt");
        let to = out.to_str().unwrap();

        let current = provider.list_versions("/a.txt").await.expect("versions")[0]
            .id
            .clone();
        assert_eq!(current, super::super::bound_current_row("55", "v1"));
        provider
            .download_version("/a.txt", &current, to)
            .await
            .expect("an unchanged file downloads by its listed row");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "live");

        std::fs::write(&out, "mine").unwrap();
        written.store(true, Ordering::SeqCst);
        let before = calls.lock().unwrap().len();
        let outcome = provider.download_version("/a.txt", &current, to).await;
        assert!(
            matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert!(
            !calls.lock().unwrap()[before..]
                .iter()
                .any(|c| c.ends_with("/content")),
            "a file written since its listing was read: {:?}",
            calls.lock().unwrap()
        );

        written.store(false, Ordering::SeqCst);
        write_during_body.store(true, Ordering::SeqCst);
        let outcome = provider.download_version("/a.txt", &current, to).await;
        assert!(
            matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        let restored = provider.restore_version("/a.txt", &current).await;
        assert!(
            matches!(restored, Err(ProviderError::NotSupported(_))),
            "{restored:?}"
        );
    }

    /// Box answers the versions `limit` at a time from `offset`, of
    /// `total_count`: every page is read, so a version on the second page
    /// is listed and restored, not refused as missing.
    #[tokio::test]
    async fn a_box_version_on_a_later_page_is_listed_and_restored() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let restored = Arc::new(AtomicBool::new(false));
        let (seen, done) = (Arc::clone(&calls), Arc::clone(&restored));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (seen, done) = (Arc::clone(&seen), Arc::clone(&done));
                async move {
                    use axum::response::IntoResponse;
                    seen.lock().unwrap().push(format!("{method} {uri}"));
                    let version = |id: &str, size: u64, at: &str| {
                        serde_json::json!({"type": "file_version", "id": id, "size": size, "modified_at": at})
                    };
                    let restored = done.load(Ordering::SeqCst);
                    match (method.as_str(), uri.path(), uri.query().unwrap_or("")) {
                        ("GET", "/folders/0/items", _) => axum::Json(serde_json::json!({
                            "entries": [{"type": "file", "id": "55", "name": "a.txt"}],
                            "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response(),
                        ("GET", "/files/55", _) => axum::Json(serde_json::json!({
                            "type": "file", "id": "55", "name": "a.txt",
                            "size": if restored { 2 } else { 9 },
                            "modified_at": if restored { "2026-01-09T00:00:00Z" } else { "2026-01-05T00:00:00Z" },
                            "file_version": {"type": "file_version", "id": if restored { "14" } else { "11" }}
                        }))
                        .into_response(),
                        ("GET", "/files/55/versions", "") => axum::Json(serde_json::json!({
                            "entries": [version("13", 4, "2026-01-03T00:00:00Z")],
                            "offset": 0, "limit": 1, "total_count": 2
                        }))
                        .into_response(),
                        ("GET", "/files/55/versions", "offset=1") => axum::Json(serde_json::json!({
                            "entries": [version("12", 2, "2026-01-02T00:00:00Z")],
                            "offset": 1, "limit": 1, "total_count": 2
                        }))
                        .into_response(),
                        ("POST", "/files/55/versions/current", _) => {
                            done.store(true, Ordering::SeqCst);
                            axum::Json(version("14", 2, "2026-01-09T00:00:00Z")).into_response()
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));

        let versions = provider.list_versions("/a.txt").await.expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["55.3131:current", "13", "12"]);
        provider
            .restore_version("/a.txt", "12")
            .await
            .expect("a version of the second page is restored");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "POST /files/55/versions/current"),
            "{calls:?}"
        );
    }

    /// A versions listing whose `total_count` grows past every page ends at
    /// the page limit with an error, and one that ends on that last page is
    /// listed whole. A promotion whose connection ends
    /// before Box answers may have been applied: it is reported applied but
    /// unconfirmed, never as a failure that a retry would send again.
    #[tokio::test]
    async fn an_endless_box_listing_stops_and_a_cut_promotion_is_unconfirmed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let pages = Arc::new(AtomicUsize::new(0));
        let (seen, served) = (Arc::clone(&calls), Arc::clone(&pages));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (seen, served) = (Arc::clone(&seen), Arc::clone(&served));
                async move {
                    use axum::response::IntoResponse;
                    seen.lock().unwrap().push(format!("{method} {uri}"));
                    let version = |id: &str| {
                        serde_json::json!({"type": "file_version", "id": id, "size": 4,
                            "modified_at": "2026-01-03T00:00:00Z"})
                    };
                    let offset: u64 = uri
                        .query()
                        .and_then(|q| q.strip_prefix("offset="))
                        .and_then(|o| o.parse().ok())
                        .unwrap_or(0);
                    match (method.as_str(), uri.path()) {
                        ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                            "entries": [{"type": "file", "id": "55", "name": "a.txt"},
                                        {"type": "file", "id": "66", "name": "b.txt"},
                                        {"type": "file", "id": "77", "name": "c.txt"}],
                            "offset": 0, "limit": 1000, "total_count": 3
                        }))
                        .into_response(),
                        ("GET", "/files/55") | ("GET", "/files/66") | ("GET", "/files/77") => {
                            let id = uri.path().trim_start_matches("/files/").to_string();
                            axum::Json(serde_json::json!({
                                "type": "file", "id": id, "name": "f", "size": 9,
                                "modified_at": "2026-01-05T00:00:00Z",
                                "file_version": {"type": "file_version", "id": "11"}
                            }))
                            .into_response()
                        }
                        ("GET", "/files/55/versions") => {
                            served.fetch_add(1, Ordering::SeqCst);
                            axum::Json(serde_json::json!({
                                "entries": [version(&format!("v{offset}"))],
                                "offset": offset, "limit": 1, "total_count": offset + 2
                            }))
                            .into_response()
                        }
                        // A history of exactly 200 one-version pages.
                        ("GET", "/files/77/versions") => axum::Json(serde_json::json!({
                            "entries": [version(&format!("w{offset}"))],
                            "offset": offset, "limit": 1, "total_count": 200
                        }))
                        .into_response(),
                        ("GET", "/files/66/versions") => axum::Json(serde_json::json!({
                            "entries": [version("12")], "offset": 0, "limit": 1, "total_count": 1
                        }))
                        .into_response(),
                        // The connection ends before an answer: the handler's
                        // task goes down with it.
                        ("POST", "/files/66/versions/current") => panic!("connection cut"),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));

        let endless = provider.list_versions("/a.txt").await;
        assert!(
            matches!(&endless, Err(ProviderError::TransferFailed(m)) if m.contains("200 pages")),
            "{endless:?}"
        );
        assert_eq!(
            pages.load(Ordering::SeqCst),
            super::super::VERSION_LISTING_MAX_PAGES
        );
        // A history that ends on the last page allowed is listed whole.
        let whole = provider
            .list_versions("/c.txt")
            .await
            .expect("a history of exactly 200 pages");
        for page in [0, 199] {
            assert!(
                whole.iter().any(|v| v.id == format!("w{page}")),
                "w{page}: {:?}",
                whole.iter().map(|v| &v.id).collect::<Vec<_>>()
            );
        }
        let asked = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("GET /files/77/versions"))
            .count();
        assert_eq!(asked, super::super::VERSION_LISTING_MAX_PAGES);
        let cut = provider.restore_version("/b.txt", "12").await;
        server.abort();
        let error = cut.expect_err("a promotion with no answer is not reported done");
        assert!(super::super::was_applied(&error), "{error:?}");
        let posts = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("POST "))
            .count();
        assert_eq!(posts, 1);
    }

    /// Box pages its versions by slot: a page holds up to `limit` versions
    /// from `offset`, maybe fewer, maybe none. The next page starts at
    /// offset plus limit, so a short page and an empty one both lead on to
    /// the older version on the page after.
    #[tokio::test]
    async fn a_short_or_empty_box_version_page_leads_on_to_the_next() {
        use axum::response::IntoResponse;
        type Pages = fn(&str) -> serde_json::Value;
        let version = |id: &str, at: &str| serde_json::json!({"type": "file_version", "id": id, "size": 4, "modified_at": at});
        let older = serde_json::json!({
            "entries": [version("13", "2026-01-03T00:00:00Z")],
            "offset": 2, "limit": 2, "total_count": 3
        });
        let empty_first: Pages =
            |_| serde_json::json!({"entries": [], "offset": 0, "limit": 2, "total_count": 3});
        let short_first: Pages = |_| {
            serde_json::json!({
                "entries": [{"type": "file_version", "id": "14", "size": 4, "modified_at": "2026-01-04T00:00:00Z"}],
                "offset": 0, "limit": 2, "total_count": 3
            })
        };
        // A first page answered at offset 1: slot 0 would be skipped.
        let wrong_first: Pages = |_| {
            serde_json::json!({
                "entries": [{"type": "file_version", "id": "14", "size": 4, "modified_at": "2026-01-04T00:00:00Z"}],
                "offset": 1, "limit": 2, "total_count": 3
            })
        };
        // Without a total: a short page is the last, a full one is refused.
        let short_untotalled: Pages = |_| {
            serde_json::json!({
                "entries": [{"type": "file_version", "id": "14", "size": 4, "modified_at": "2026-01-04T00:00:00Z"}],
                "offset": 0, "limit": 2
            })
        };
        let full_untotalled: Pages = |_| {
            serde_json::json!({
                "entries": [
                    {"type": "file_version", "id": "15", "size": 4, "modified_at": "2026-01-04T00:00:00Z"},
                    {"type": "file_version", "id": "14", "size": 4, "modified_at": "2026-01-03T00:00:00Z"}
                ],
                "offset": 0, "limit": 2
            })
        };
        for (first, expected) in [
            (empty_first, Ok(vec!["55.3131:current", "13"])),
            (short_first, Ok(vec!["55.3131:current", "14", "13"])),
            (wrong_first, Err("offset 1 for offset 0")),
            (short_untotalled, Ok(vec!["55.3131:current", "14"])),
            (full_untotalled, Err("without its total")),
        ] {
            let older = older.clone();
            let app =
                axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
                    let older = older.clone();
                    async move {
                        match (uri.path(), uri.query().unwrap_or("")) {
                            ("/folders/0/items", _) => axum::Json(serde_json::json!({
                                "entries": [{"type": "file", "id": "55", "name": "a.txt"}],
                                "offset": 0, "limit": 1000, "total_count": 1
                            }))
                            .into_response(),
                            ("/files/55", _) => axum::Json(serde_json::json!({
                                "type": "file", "id": "55", "name": "a.txt", "size": 9,
                                "modified_at": "2026-01-05T00:00:00Z",
                                "file_version": {"type": "file_version", "id": "11"}
                            }))
                            .into_response(),
                            ("/files/55/versions", "") => axum::Json(first("")).into_response(),
                            ("/files/55/versions", "offset=2") => axum::Json(older).into_response(),
                            _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = fixture_connected();
            provider.api_base_override = Some(format!("http://{addr}"));
            let listed = provider.list_versions("/a.txt").await;
            server.abort();
            let expected = match expected {
                Ok(expected) => expected,
                Err(said) => {
                    assert!(
                        matches!(&listed, Err(ProviderError::ParseError(m)) if m.contains(said)),
                        "{listed:?}"
                    );
                    continue;
                }
            };
            let ids: Vec<String> = listed
                .expect("versions")
                .into_iter()
                .map(|v| v.id)
                .collect();
            assert_eq!(ids, expected);
        }
    }

    /// The bare `current` id reads the file as its bound row does: a 206
    /// fragment is refused and the destination stays as it was.
    #[tokio::test]
    async fn a_partial_answer_for_the_bare_current_row_is_not_saved() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::any(|uri: axum::http::Uri| async move {
                match uri.path() {
                    "/folders/0/items" => axum::Json(serde_json::json!({
                        "entries": [{"type": "file", "id": "55", "name": "a.txt"}],
                        "offset": 0, "limit": 1000, "total_count": 1
                    }))
                    .into_response(),
                    "/files/55/content" => {
                        (axum::http::StatusCode::PARTIAL_CONTENT, "li").into_response()
                    }
                    _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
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

    /// A promotion whose answer does not come within the read timeout may
    /// have been applied: it is an applied, unconfirmed restore, never a
    /// `Timeout` a caller would retry into a second promotion.
    #[tokio::test]
    async fn a_box_promotion_that_times_out_is_applied_not_retried() {
        let promotions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&promotions);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let counted = std::sync::Arc::clone(&counted);
                async move {
                    use axum::response::IntoResponse;
                    let version = |id: &str| {
                        serde_json::json!({"type": "file_version", "id": id, "size": 2,
                        "modified_at": "2026-01-02T00:00:00Z"})
                    };
                    match (method.as_str(), uri.path()) {
                        ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                            "entries": [{"type": "file", "id": "55", "name": "a.txt"}],
                            "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response(),
                        ("GET", "/files/55") => axum::Json(serde_json::json!({
                            "type": "file", "id": "55", "name": "a.txt", "size": 9,
                            "modified_at": "2026-01-05T00:00:00Z", "file_version": {"id": "11"}
                        }))
                        .into_response(),
                        ("GET", "/files/55/versions") => axum::Json(serde_json::json!({
                            "entries": [version("12")], "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response(),
                        ("POST", "/files/55/versions/current") => {
                            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                            axum::Json(version("14")).into_response()
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.client = reqwest::Client::builder()
            .read_timeout(std::time::Duration::from_millis(500))
            .build()
            .unwrap();
        let outcome = provider.restore_version("/a.txt", "12").await;
        assert!(
            outcome.as_ref().is_err_and(super::super::was_applied),
            "{outcome:?}"
        );
        // One promotion, never sent again after its timeout.
        assert_eq!(promotions.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Box answers a promotion with the version it made: a restore is done
    /// when that version is the file's current one, and not when another
    /// version of the same size took its place meanwhile, nor when the
    /// answer naming it cannot be read (accepted, not confirmed).
    #[tokio::test]
    async fn a_box_restore_is_confirmed_by_the_version_the_promotion_made() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        // (current version after, promotion answer readable, confirmed,
        // the head read after the promotion fails, another file (99) at the
        // path after the promotion)
        for (current_after, readable, confirmed, head_fails, replaced) in [
            ("14", true, true, false, false),
            ("15", true, false, false, false),
            ("14", false, false, false, false),
            ("14", true, false, true, false),
            ("14", true, false, false, true),
        ] {
            let restored = Arc::new(AtomicBool::new(false));
            let done = Arc::clone(&restored);
            let reads_after = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let done = Arc::clone(&done);
                    let reads_after = Arc::clone(&reads_after);
                    async move {
                        use axum::response::IntoResponse;
                        let after = done.load(Ordering::SeqCst);
                        let version = |id: &str| {
                            serde_json::json!({"type": "file_version", "id": id, "size": 2,
                                "modified_at": "2026-01-02T00:00:00Z"})
                        };
                        match (method.as_str(), uri.path()) {
                            ("GET", "/folders/0/items") => axum::Json(serde_json::json!({
                                "entries": [{"type": "file",
                                    "id": if after && replaced { "99" } else { "55" },
                                    "name": "a.txt"}],
                                "offset": 0, "limit": 1000, "total_count": 1
                            }))
                            .into_response(),
                            ("GET", "/files/99") => axum::Json(serde_json::json!({
                                "type": "file", "id": "99", "name": "a.txt", "size": 2,
                                "modified_at": "2026-01-09T00:00:00Z",
                                "file_version": {"id": "21"}
                            }))
                            .into_response(),
                            ("GET", "/files/99/versions") => axum::Json(serde_json::json!({
                                "entries": [version("12")], "offset": 0, "limit": 1000, "total_count": 1
                            }))
                            .into_response(),
                            ("GET", "/files/55")
                                if after
                                    && head_fails
                                    && reads_after.fetch_add(1, Ordering::SeqCst) > 0 =>
                            {
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
                            }
                            ("GET", "/files/55") => axum::Json(serde_json::json!({
                                "type": "file", "id": "55", "name": "a.txt",
                                "size": if after { 2 } else { 9 },
                                "modified_at": if after { "2026-01-09T00:00:00Z" } else { "2026-01-05T00:00:00Z" },
                                "file_version": {"id": if after { current_after } else { "11" }}
                            }))
                            .into_response(),
                            ("GET", "/files/55/versions") => axum::Json(serde_json::json!({
                                "entries": [version("12")], "offset": 0, "limit": 1000, "total_count": 1
                            }))
                            .into_response(),
                            ("POST", "/files/55/versions/current") => {
                                done.store(true, Ordering::SeqCst);
                                if !readable {
                                    // Accepted, the answer cut short.
                                    return r#"{"type":"file_ver"#.into_response();
                                }
                                axum::Json(version("14")).into_response()
                            }
                            _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = fixture_connected();
            provider.api_base_override = Some(format!("http://{addr}"));
            let outcome = provider.restore_version("/a.txt", "12").await;
            if confirmed {
                outcome.expect("the promoted version is current");
            } else if head_fails {
                assert!(
                    matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("answered the restore") && m.contains("could not be read")),
                    "{outcome:?}"
                );
                assert!(
                    super::super::was_applied(outcome.as_ref().unwrap_err()),
                    "{outcome:?}"
                );
            } else if readable {
                assert!(
                    matches!(&outcome, Err(ProviderError::TransferFailed(m))
                        if m.contains("list its versions again")
                            && m.contains("another file") == replaced),
                    "{outcome:?}"
                );
                assert!(
                    super::super::was_applied(outcome.as_ref().unwrap_err()),
                    "{outcome:?}"
                );
            } else {
                assert!(
                    matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("accepted the restore") && m.contains("not confirmed")),
                    "{outcome:?}"
                );
            }
        }
    }

    /// Row 0 of the versions dialog, `current`, is the file itself: its
    /// download is `/files/{id}/content` with no `version`, its restore sends
    /// no request at all, and a past version still downloads by its own id.
    #[tokio::test]
    async fn the_current_row_is_the_file_itself_and_a_past_one_its_version() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        // Every request is recorded whatever its method; the content is
        // served with no `version` (the file) or exactly `version=12`.
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let seen = Arc::clone(&seen);
                async move {
                    use axum::response::IntoResponse;
                    seen.lock().unwrap().push(format!("{method} {uri}"));
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    let versions: Vec<String> = url
                        .query_pairs()
                        .filter(|(k, _)| k == "version")
                        .map(|(_, v)| v.into_owned())
                        .collect();
                    if method != axum::http::Method::GET {
                        return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                    }
                    match (uri.path(), versions.as_slice()) {
                        ("/folders/0/items", _) => axum::Json(serde_json::json!({
                            "entries": [{"type": "file", "id": "55", "name": "a.txt"}],
                            "offset": 0, "limit": 1000, "total_count": 1
                        }))
                        .into_response(),
                        ("/files/55/content", []) => "live".into_response(),
                        ("/files/55/content", [v]) if v == "12" => "twelve".into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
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
            .download_version("/a.txt", "12", out)
            .await
            .expect("a past version downloads by its id");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "twelve");

        // The listed current row: file 55 by its id; listed from file 56,
        // it is refused before any content request and restores nothing.
        provider
            .download_version("/a.txt", "55:current", out)
            .await
            .expect("the listed current row downloads file 55");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "live");
        let before = calls.lock().unwrap().len();
        let refused = provider.download_version("/a.txt", "56:current", out).await;
        assert!(
            matches!(&refused, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{refused:?}"
        );
        for id in ["55:current", "56:current"] {
            let restored = provider.restore_version("/a.txt", id).await;
            assert!(
                matches!(restored, Err(ProviderError::NotSupported(_))),
                "{restored:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(out).unwrap(), "live");
        assert!(
            calls.lock().unwrap()[before..]
                .iter()
                .all(|c| !c.contains("/content")),
            "{calls:?}"
        );
    }

    /// One item of [`provider_on_box`]: id, name, parent id, `file` or `folder`.
    type BoxDoubleItem = (String, String, String, String);

    /// A Box double keeping `items` (id, name, parent id, kind; the root is
    /// `0`, and the parent `trash:P` stands for an item trashed from the
    /// folder `P`) in memory: folder listings, an item's own GET and copy
    /// (`/files/{id}` or `/folders/{id}`, 404 for an id that is not of that
    /// kind), a folder create (`POST /folders`), a rename or move (`PUT
    /// /folders/{id}` or `PUT /files/{id}`, the same 404), a delete (`DELETE
    /// /folders/{id}` takes the folder and everything under it), the trash
    /// listing with each item's `parent`, a purge from the trash (`DELETE
    /// /{kind}s/{id}/trash`) and a small upload (`POST /files/content`, 404
    /// into a folder that is gone). Box names ignore letter case, so a name
    /// taken in another case answers 409 `item_name_in_use`. Returns a
    /// provider pointed at it, the items, and every change as `create NAME in
    /// PARENT as ID`, `put KIND ID NAME in PARENT`, `copy KIND ID NAME in
    /// PARENT`, `delete KIND ID`, `purge KIND ID` or `upload NAME in PARENT`.
    #[allow(clippy::type_complexity)]
    async fn provider_on_box(
        items: &[(&str, &str, &str, &str)],
    ) -> (
        BoxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<BoxDoubleItem>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::{http::StatusCode, response::IntoResponse};
        use std::sync::{Arc, Mutex};
        let store: Arc<Mutex<Vec<BoxDoubleItem>>> = Arc::new(Mutex::new(
            items
                .iter()
                .map(|(id, name, parent, kind)| {
                    (
                        id.to_string(),
                        name.to_string(),
                        parent.to_string(),
                        kind.to_string(),
                    )
                })
                .collect(),
        ));
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let next_id = Arc::new(std::sync::atomic::AtomicUsize::new(100));
        let (held, seen) = (Arc::clone(&store), Arc::clone(&changes));
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (held, seen, next_id) =
                    (Arc::clone(&held), Arc::clone(&seen), Arc::clone(&next_id));
                async move {
                    let method = req.method().as_str().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    let text = String::from_utf8_lossy(&body).to_string();
                    let mut items = held.lock().unwrap();
                    let error = |status: StatusCode, code: &str| {
                        (
                            status,
                            axum::Json(serde_json::json!({
                                "type": "error", "status": status.as_u16(), "code": code,
                            })),
                        )
                            .into_response()
                    };
                    let is_folder = |items: &Vec<BoxDoubleItem>, id: &str| {
                        id == "0" || items.iter().any(|i| i.0 == id && i.3 == "folder")
                    };
                    let taken = |items: &Vec<BoxDoubleItem>, parent: &str, name: &str, id: &str| {
                        items
                            .iter()
                            .any(|i| i.2 == parent && i.1.eq_ignore_ascii_case(name) && i.0 != id)
                    };
                    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
                    match (method.as_str(), segments.as_slice()) {
                        ("GET", ["folders", "trash", "items"]) => {
                            let entries: Vec<serde_json::Value> = items
                                .iter()
                                .filter_map(|i| {
                                    let from = i.2.strip_prefix("trash:")?;
                                    Some(serde_json::json!({
                                        "type": i.3, "id": i.0, "name": i.1,
                                        "parent": { "type": "folder", "id": from },
                                    }))
                                })
                                .collect();
                            axum::Json(serde_json::json!({
                                "total_count": entries.len(),
                                "entries": entries,
                                "offset": 0,
                                "limit": 1000,
                            }))
                            .into_response()
                        }
                        ("DELETE", [endpoint @ ("folders" | "files"), id, "trash"]) => {
                            let kind = endpoint.trim_end_matches('s');
                            seen.lock().unwrap().push(format!("purge {kind} {id}"));
                            items.retain(|i| i.0 != *id);
                            StatusCode::NO_CONTENT.into_response()
                        }
                        ("GET", [endpoint @ ("folders" | "files"), id]) => {
                            let kind = endpoint.trim_end_matches('s');
                            let item = if *id == "0" && kind == "folder" {
                                Some(("0", "All Files"))
                            } else {
                                items
                                    .iter()
                                    .find(|i| i.0 == *id && i.3 == kind)
                                    .map(|i| (i.0.as_str(), i.1.as_str()))
                            };
                            match item {
                                Some((id, name)) => axum::Json(serde_json::json!({
                                    "type": kind, "id": id, "name": name, "size": 1,
                                }))
                                .into_response(),
                                None => error(StatusCode::NOT_FOUND, "not_found"),
                            }
                        }
                        ("POST", [endpoint @ ("folders" | "files"), id, "copy"]) => {
                            let kind = endpoint.trim_end_matches('s');
                            if !items.iter().any(|i| i.0 == *id && i.3 == kind) {
                                return error(StatusCode::NOT_FOUND, "not_found");
                            }
                            let args: serde_json::Value = serde_json::from_str(&text).unwrap();
                            let name = args["name"].as_str().unwrap().to_string();
                            let parent = args["parent"]["id"].as_str().unwrap().to_string();
                            if taken(&items, &parent, &name, "") {
                                return error(StatusCode::CONFLICT, "item_name_in_use");
                            }
                            seen.lock()
                                .unwrap()
                                .push(format!("copy {kind} {id} {name} in {parent}"));
                            let copy = next_id
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                .to_string();
                            items.push((copy.clone(), name, parent, kind.to_string()));
                            (
                                StatusCode::CREATED,
                                axum::Json(serde_json::json!({ "type": kind, "id": copy })),
                            )
                                .into_response()
                        }
                        ("GET", ["folders", id, "items"]) => {
                            if !is_folder(&items, id) {
                                return error(StatusCode::NOT_FOUND, "not_found");
                            }
                            let entries: Vec<serde_json::Value> = items
                                .iter()
                                .filter(|i| i.2 == *id)
                                .map(|i| serde_json::json!({ "type": i.3, "id": i.0, "name": i.1 }))
                                .collect();
                            axum::Json(serde_json::json!({
                                "total_count": entries.len(),
                                "entries": entries,
                                "offset": 0,
                                "limit": 1000,
                            }))
                            .into_response()
                        }
                        ("POST", ["folders"]) => {
                            let args: serde_json::Value = serde_json::from_str(&text).unwrap();
                            let name = args["name"].as_str().unwrap().to_string();
                            let parent = args["parent"]["id"].as_str().unwrap().to_string();
                            if !is_folder(&items, &parent) {
                                return error(StatusCode::NOT_FOUND, "not_found");
                            }
                            if taken(&items, &parent, &name, "") {
                                return error(StatusCode::CONFLICT, "item_name_in_use");
                            }
                            let id = next_id
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                .to_string();
                            seen.lock()
                                .unwrap()
                                .push(format!("create {name} in {parent} as {id}"));
                            items.push((id.clone(), name, parent, "folder".to_string()));
                            (
                                StatusCode::CREATED,
                                axum::Json(serde_json::json!({ "type": "folder", "id": id })),
                            )
                                .into_response()
                        }
                        ("PUT", [endpoint @ ("folders" | "files"), id]) => {
                            let kind = endpoint.trim_end_matches('s');
                            let Some(at) = items.iter().position(|i| i.0 == *id && i.3 == kind)
                            else {
                                return error(StatusCode::NOT_FOUND, "not_found");
                            };
                            let args: serde_json::Value = serde_json::from_str(&text).unwrap();
                            let name = args["name"].as_str().unwrap().to_string();
                            let parent = args["parent"]["id"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| items[at].2.clone());
                            if taken(&items, &parent, &name, id) {
                                return error(StatusCode::CONFLICT, "item_name_in_use");
                            }
                            seen.lock()
                                .unwrap()
                                .push(format!("put {kind} {id} {name} in {parent}"));
                            items[at].1 = name;
                            items[at].2 = parent;
                            axum::Json(serde_json::json!({ "type": kind, "id": id }))
                                .into_response()
                        }
                        ("DELETE", [endpoint @ ("folders" | "files"), id]) => {
                            let kind = endpoint.trim_end_matches('s');
                            // As Box answers `recursive=false` on a folder
                            // that holds anything.
                            if kind == "folder"
                                && query.contains("recursive=false")
                                && items.iter().any(|i| i.2 == *id)
                            {
                                seen.lock()
                                    .unwrap()
                                    .push(format!("refuse folder {id} not empty"));
                                return error(StatusCode::BAD_REQUEST, "folder_not_empty");
                            }
                            seen.lock().unwrap().push(format!("delete {kind} {id}"));
                            let mut gone = vec![id.to_string()];
                            while let Some(at) = items.iter().position(|i| gone.contains(&i.2)) {
                                gone.push(items.remove(at).0);
                            }
                            items.retain(|i| i.0 != *id);
                            StatusCode::NO_CONTENT.into_response()
                        }
                        ("POST", ["files", "content"]) => {
                            // The `attributes` part is the one JSON line.
                            let attributes: serde_json::Value = text
                                .lines()
                                .find_map(|line| serde_json::from_str(line).ok())
                                .unwrap();
                            let name = attributes["name"].as_str().unwrap().to_string();
                            let parent = attributes["parent"]["id"].as_str().unwrap().to_string();
                            if !is_folder(&items, &parent) {
                                return error(StatusCode::NOT_FOUND, "not_found");
                            }
                            if taken(&items, &parent, &name, "") {
                                return error(StatusCode::CONFLICT, "item_name_in_use");
                            }
                            let id = next_id
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                .to_string();
                            seen.lock()
                                .unwrap()
                                .push(format!("upload {name} in {parent}"));
                            items.push((id.clone(), name, parent, "file".to_string()));
                            (
                                StatusCode::CREATED,
                                axum::Json(serde_json::json!({ "entries": [{ "id": id }] })),
                            )
                                .into_response()
                        }
                        _ => (StatusCode::BAD_REQUEST, "unexpected").into_response(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.upload_base_override = Some(format!("http://{addr}"));
        (provider, store, changes)
    }

    /// Round 2 of the 4.2.1 review: `rmdir` sent `recursive=true`, so a
    /// folder that still held a file went to the trash with it after a
    /// listing that had shown nothing. It sends `recursive=false`, which Box
    /// refuses with `folder_not_empty` on the server, and only
    /// `rmdir_recursive` takes the content along.
    #[tokio::test]
    async fn rmdir_is_refused_by_box_on_a_folder_that_holds_anything() {
        let (mut p, store, changes) = provider_on_box(&[
            ("1", "A", "0", "folder"),
            ("11", "f.txt", "1", "file"),
            ("2", "E", "0", "folder"),
        ])
        .await;
        let refused = p.rmdir("/A").await;
        assert!(
            matches!(refused, Err(ProviderError::DirectoryNotEmpty(_))),
            "{refused:?}"
        );
        assert!(
            store.lock().unwrap().iter().any(|i| i.0 == "11"),
            "the file under A stayed"
        );
        p.rmdir("/E").await.expect("an empty folder goes");
        p.rmdir_recursive("/A")
            .await
            .expect("recursive takes the content");
        assert_eq!(
            *changes.lock().unwrap(),
            [
                "refuse folder 1 not empty",
                "delete folder 2",
                "delete folder 1"
            ]
        );
    }

    /// The file lookup matched the name alone, so for a folder it found the
    /// folder and the rename went to `PUT /files/{folder id}`, which Box
    /// answers 404: a folder could not be renamed or moved. It goes to
    /// `/folders` now, and a file still to `/files`.
    #[tokio::test]
    async fn a_folder_is_renamed_through_the_folders_endpoint() {
        let (mut p, _, changes) = provider_on_box(&[
            ("1", "A", "0", "folder"),
            ("2", "B", "0", "folder"),
            ("11", "f.txt", "1", "file"),
        ])
        .await;
        p.rename("/A", "/C").await.expect("folder rename");
        p.rename("/C/f.txt", "/B/g.txt").await.expect("file move");
        assert_eq!(
            *changes.lock().unwrap(),
            ["put folder 1 C in 0", "put file 11 g.txt in 2"]
        );
    }

    /// The file lookup found folders too, so `stat` of a folder asked
    /// `/files/{folder id}`, whose 404 did not parse (ParseError). It goes by
    /// the item's type now; a file and the root still stat.
    #[tokio::test]
    async fn stat_of_a_folder_uses_the_folders_endpoint() {
        let (mut p, _, _) =
            provider_on_box(&[("1", "A", "0", "folder"), ("11", "f.txt", "1", "file")]).await;
        let folder = p.stat("/A").await.expect("stat folder");
        assert!(folder.is_dir && folder.name == "A", "{folder:?}");
        let file = p.stat("/A/f.txt").await.expect("stat file");
        assert!(!file.is_dir && file.name == "f.txt", "{file:?}");
        let root = p.stat("/").await.expect("stat root");
        assert!(root.is_dir, "{root:?}");
    }

    /// A server-side copy of a folder went to `/files/{id}/copy`, which Box
    /// answers 404: a folder could not be copied. It goes by the item's
    /// type now, and a file still to `/files`.
    #[tokio::test]
    async fn a_folder_copy_uses_the_folders_endpoint() {
        let (mut p, _, changes) =
            provider_on_box(&[("1", "A", "0", "folder"), ("11", "f.txt", "1", "file")]).await;
        p.server_side_copy("/A", "/B").await.expect("folder copy");
        p.server_side_copy("/A/f.txt", "/g.txt")
            .await
            .expect("file copy");
        assert_eq!(
            *changes.lock().unwrap(),
            ["copy folder 1 B in 0", "copy file 11 g.txt in 0"]
        );
    }

    /// The purge after a delete looked the trash up by name alone: with
    /// `/old/a.txt` and `/new/a.txt` both trashed, `delete_permanent` of
    /// `/new/a.txt` purged `/old/a.txt`, listed first. It takes the item
    /// trashed from the path's folder.
    #[tokio::test]
    async fn a_permanent_delete_takes_the_trashed_item_of_its_own_folder() {
        let (mut p, _, changes) = provider_on_box(&[
            ("1", "old", "0", "folder"),
            ("2", "new", "0", "folder"),
            ("11", "a.txt", "trash:1", "file"),
            ("12", "a.txt", "trash:2", "file"),
        ])
        .await;
        assert!(p.delete_permanent("/new/a.txt").await.expect("purge"));
        assert_eq!(*changes.lock().unwrap(), ["purge file 12"]);
        // No folder to tell which trashed `a.txt` is this path: none.
        assert!(!p.delete_permanent("/gone/a.txt").await.expect("no folder"));
        assert_eq!(changes.lock().unwrap().len(), 1);
    }

    /// Two generations of `a.txt` trashed from `/new`: the purge took the
    /// first one listed, which the trash cannot tell to be this path. It is
    /// refused, as Proton refuses it, and nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_two_trashed_items_of_one_name() {
        let (mut p, _, changes) = provider_on_box(&[
            ("2", "new", "0", "folder"),
            ("11", "a.txt", "trash:2", "file"),
            ("12", "a.txt", "trash:2", "file"),
        ])
        .await;
        let outcome = p.delete_permanent("/new/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("2 items")),
            "{outcome:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// A one-byte local file to upload.
    fn local_file() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"x").unwrap();
        file
    }

    /// Box names ignore letter case, and the id cache keeps the spelling
    /// each lookup used: after another client renamed `A` to `a`, the
    /// folder was cached as both `/A` and `/a`. `mv /a /B` forgot nothing
    /// (later only `/a`), so once a new `/A` was made, `put /A/f` landed in
    /// `/B`. Every capitalization of both paths is forgotten.
    #[tokio::test]
    async fn after_a_move_a_new_folder_of_the_old_name_gets_the_upload() {
        let (mut p, items, changes) = provider_on_box(&[("1", "A", "0", "folder")]).await;
        p.list("/A").await.expect("list /A");
        items.lock().unwrap()[0].1 = "a".to_string();
        p.list("/a").await.expect("list /a");
        p.rename("/a", "/B").await.expect("mv /a /B");
        p.mkdir("/A").await.expect("mkdir /A");
        let file = local_file();
        p.upload(file.path().to_str().unwrap(), "/A/f", None)
            .await
            .expect("put /A/f");
        assert_eq!(
            *changes.lock().unwrap(),
            [
                "put folder 1 B in 0",
                "create A in 0 as 100",
                "upload f in 100"
            ]
        );
    }

    /// Trashing or removing `/a` forgot nothing (trash) or only the exact
    /// key (rmdir): `/A/sub`, cached before another client changed the
    /// case, kept the id of the trashed folder, and a new `/A/sub` never got
    /// what was put there.
    #[tokio::test]
    async fn after_a_folder_is_trashed_a_new_one_of_that_name_gets_the_upload() {
        for trash in [true, false] {
            let (mut p, items, changes) =
                provider_on_box(&[("1", "A", "0", "folder"), ("2", "sub", "1", "folder")]).await;
            p.list("/A/sub").await.expect("list /A/sub");
            items.lock().unwrap()[0].1 = "a".to_string();
            p.list("/a/sub").await.expect("list /a/sub");
            if trash {
                p.trash_files(&["/a".to_string()]).await.expect("trash /a");
            } else {
                p.rmdir_recursive("/a").await.expect("rmdir /a");
            }
            p.mkdir("/A").await.expect("mkdir /A");
            p.mkdir("/A/sub").await.expect("mkdir /A/sub");
            let file = local_file();
            p.upload(file.path().to_str().unwrap(), "/A/sub/f", None)
                .await
                .expect("put /A/sub/f");
            assert_eq!(
                changes.lock().unwrap()[1..],
                [
                    "create A in 0 as 100",
                    "create sub in 100 as 101",
                    "upload f in 101"
                ],
                "trash: {trash}"
            );
        }
    }

    #[test]
    fn clone_for_transfer_requires_connection() {
        let p = BoxProvider::new(demo_cfg());
        assert!(!p.is_connected());
        assert!(matches!(
            p.clone_for_transfer(),
            Err(ProviderError::NotConnected)
        ));
    }

    #[test]
    fn connected_clone_succeeds_and_reports_same_provider_type() {
        let p = fixture_connected();
        let worker = p.clone_for_transfer().expect("connected clone");
        assert_eq!(worker.provider_type(), ProviderType::Box);
        assert!(worker.is_connected());
        assert_eq!(
            p.transfer_executor_kind(),
            ProviderTransferExecutorKind::HttpClonePool
        );
        assert_eq!(p.transfer_executor_max_sessions(), 4);
    }

    #[test]
    fn clone_and_primary_are_distinct_objects() {
        let p = fixture_connected();
        let worker = p.clone_for_transfer().expect("clone");
        let primary_ptr = &p as *const _ as usize;
        let worker_ptr = worker.as_ref() as *const dyn StorageProvider as *const () as usize;
        assert_ne!(primary_ptr, worker_ptr);
    }

    #[test]
    fn clone_shares_oauth_refresh_guard() {
        let p = fixture_connected();
        let worker = p.clone_transfer_worker();
        assert!(std::sync::Arc::ptr_eq(
            &p.oauth_manager.refresh_guard_for_test(),
            &worker.oauth_manager.refresh_guard_for_test()
        ));
    }

    #[test]
    fn clone_does_not_multiply_full_id_cache() {
        let mut p = fixture_connected();
        p.current_path = "/projects/alpha".to_string();
        p.current_folder_id = "fld-alpha".to_string();
        // Inflate primary cache well beyond the worker seed.
        for i in 0..200 {
            p.id_cache.insert(format!("/noise/{i}"), format!("id-{i}"));
        }
        assert!(p.id_cache.len() > 100);

        let worker = p.clone_transfer_worker();
        assert_eq!(worker.id_cache.len(), 2, "seed only root + current path");
        assert_eq!(worker.id_cache.get("/").map(String::as_str), Some("0"));
        assert_eq!(
            worker.id_cache.get("/projects/alpha").map(String::as_str),
            Some("fld-alpha")
        );
        assert!(!worker.id_cache.contains_key("/noise/0"));
        // Primary cache untouched.
        assert!(p.id_cache.len() > 100);
    }

    #[test]
    fn runtime_composition_yields_http_clone_pool_when_connected() {
        use crate::provider_transfer_executor::{
            compose_runtime_transfer_capabilities, resolve_session_model,
        };
        use crate::transfer_dag::Capability;

        let p = fixture_connected();
        let can_clone = p.clone_for_transfer().is_ok();
        assert!(can_clone);
        let caps = compose_runtime_transfer_capabilities(
            &p.transfer_capabilities(),
            p.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.session_pool, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(4));
        assert_eq!(caps.max_chunk_slots, Some(4));

        let model = resolve_session_model(
            ProviderType::Box,
            &caps,
            p.transfer_executor_kind(),
            can_clone,
            p.transfer_executor_max_sessions(),
            8,
        );
        assert!(matches!(
            model,
            crate::provider_transfer_executor::ProviderExecutorSessionModel::HttpClonePool { .. }
        ));
        assert_eq!(model.max_leases(), 4);
    }

    #[test]
    fn forced_clone_failure_demotes_runtime_file_parallelism() {
        use crate::provider_transfer_executor::compose_runtime_transfer_capabilities;
        use crate::transfer_dag::Capability;

        let p = BoxProvider::new(demo_cfg());
        assert_eq!(
            p.transfer_executor_kind(),
            ProviderTransferExecutorKind::HttpClonePool
        );
        let can_clone = p.clone_for_transfer().is_ok();
        assert!(!can_clone);
        let caps = compose_runtime_transfer_capabilities(
            &p.transfer_capabilities(),
            p.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.session_pool, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
        assert_eq!(caps.max_chunk_slots, Some(4));
    }

    #[tokio::test]
    async fn concurrent_part_puts_overlap_on_independent_workers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        use axum::{extract::Request, http::StatusCode, routing::put, Router};

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let digests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let gate = Arc::new(tokio::sync::Barrier::new(4));

        let in_flight_h = Arc::clone(&in_flight);
        let peak_h = Arc::clone(&peak);
        let count_h = Arc::clone(&request_count);
        let ranges_h = Arc::clone(&ranges);
        let digests_h = Arc::clone(&digests);
        let gate_h = Arc::clone(&gate);

        let app = Router::new().route(
            "/part",
            put(move |req: Request| {
                let in_flight = Arc::clone(&in_flight_h);
                let peak = Arc::clone(&peak_h);
                let count = Arc::clone(&count_h);
                let ranges = Arc::clone(&ranges_h);
                let digests = Arc::clone(&digests_h);
                let gate = Arc::clone(&gate_h);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let range = req
                        .headers()
                        .get("Content-Range")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let digest = req
                        .headers()
                        .get("Digest")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    ranges.lock().unwrap().push(range.clone());
                    digests.lock().unwrap().push(digest);

                    // Extract offset for part_id.
                    let offset = range
                        .strip_prefix("bytes ")
                        .and_then(|s| s.split('-').next())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let part_id = format!("pid-{offset}");

                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    gate.wait().await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    let _ = axum::body::to_bytes(req.into_body(), 1024 * 1024).await;
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "part": {
                                "part_id": part_id,
                                "offset": offset,
                                "size": 1024,
                                "sha1": "ignored"
                            }
                        })),
                    )
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let primary = fixture_connected();
        let base = format!("http://{addr}/part");
        let meta = BoxMultipartMeta {
            session_id: "sess-box".to_string(),
            upload_part_url: base,
            commit_url: format!("http://{addr}/commit"),
            total: 4 * 1024,
            part: 1024,
            local_path: "/tmp/unused.bin".to_string(),
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };

        let mut workers: Vec<Box<dyn StorageProvider>> = (0..4)
            .map(|_| primary.clone_for_transfer().expect("clone"))
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for (i, mut worker) in workers.drain(..).enumerate() {
            let handle = handle.clone();
            let part = (i as u32) + 1;
            set.spawn(async move {
                worker
                    .upload_part(&handle, part, vec![b'x'; 64])
                    .await
                    .map_err(|e| e.to_string())
            });
        }
        let mut receipts = Vec::new();
        while let Some(res) = set.join_next().await {
            receipts.push(res.expect("join").expect("upload_part"));
        }
        receipts.sort_by_key(|r| r.part_number);
        assert_eq!(receipts.len(), 4);
        for (i, r) in receipts.iter().enumerate() {
            assert_eq!(r.part_number, (i as u32) + 1);
            let receipt: BoxPartReceipt = serde_json::from_str(&r.etag).expect("receipt");
            assert_eq!(receipt.offset, (i as u64) * 1024);
            assert_eq!(receipt.size, 64); // actual body size encoded in receipt
            assert!(!receipt.part_id.is_empty());
            assert!(!receipt.sha1.is_empty());
        }

        let mut seen_ranges = ranges.lock().unwrap().clone();
        seen_ranges.sort();
        assert_eq!(
            seen_ranges,
            vec![
                "bytes 0-63/4096".to_string(),
                "bytes 1024-1087/4096".to_string(),
                "bytes 2048-2111/4096".to_string(),
                "bytes 3072-3135/4096".to_string(),
            ]
        );
        for d in digests.lock().unwrap().iter() {
            assert!(d.starts_with("sha="), "chunk digest header: {d}");
        }

        assert_eq!(request_count.load(Ordering::SeqCst), 4);
        assert_eq!(peak.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn out_of_order_part_completion_returns_requested_receipts() {
        use axum::{http::StatusCode, routing::put, Router};

        let app = Router::new().route(
            "/part",
            put(|req: axum::extract::Request| async move {
                let range = req
                    .headers()
                    .get("Content-Range")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let offset = range
                    .strip_prefix("bytes ")
                    .and_then(|s| s.split('-').next())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let delay_ms = 20u64 * (4u64.saturating_sub(offset / 1024));
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                let _ = axum::body::to_bytes(req.into_body(), 64 * 1024).await;
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({
                        "part": {
                            "part_id": format!("p{offset}"),
                            "offset": offset,
                            "size": 32,
                            "sha1": "x"
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let primary = fixture_connected();
        let meta = BoxMultipartMeta {
            session_id: "sess-ooo".into(),
            upload_part_url: format!("http://{addr}/part"),
            commit_url: format!("http://{addr}/commit"),
            total: 4096,
            part: 1024,
            local_path: "/tmp/x.bin".into(),
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };
        let mut set = tokio::task::JoinSet::new();
        for part in [4u32, 1, 3, 2] {
            let mut worker = primary.clone_for_transfer().unwrap();
            let handle = handle.clone();
            set.spawn(async move {
                worker
                    .upload_part(&handle, part, vec![0u8; 32])
                    .await
                    .map(|r| (part, r))
                    .map_err(|e| e.to_string())
            });
        }
        let mut got = Vec::new();
        while let Some(res) = set.join_next().await {
            let (requested, receipt) = res.unwrap().unwrap();
            assert_eq!(receipt.part_number, requested);
            got.push(receipt.part_number);
        }
        got.sort();
        assert_eq!(got, vec![1, 2, 3, 4]);
        server.abort();
    }

    /// A commit double answering 202 Accepted (`Retry-After: 0`) to the first
    /// `accepted` commits and then `final_status`; returns the outcome of
    /// `commit_upload_session` and how many commits the double read.
    async fn commit_against(
        accepted: usize,
        final_status: u16,
    ) -> (Result<(), ProviderError>, usize) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().route(
            "/commit",
            axum::routing::post(move || {
                let seen = Arc::clone(&seen);
                async move {
                    let call = seen.fetch_add(1, Ordering::SeqCst);
                    let status = if call < accepted { 202 } else { final_status };
                    axum::response::Response::builder()
                        .status(status)
                        .header("retry-after", "0")
                        .body(axum::body::Body::from("{}"))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let provider = fixture_connected();
        let outcome = provider
            .commit_upload_session(
                &format!("http://{addr}/commit"),
                &serde_json::json!({ "parts": [] }),
                "sha",
            )
            .await;
        server.abort();
        (outcome, calls.load(Ordering::SeqCst))
    }

    /// Box answers 202 Accepted while it is still processing the parts, and
    /// documents that the commit is to be sent again after Retry-After: the
    /// file does not exist yet. Both commit paths took the 202 as success.
    #[tokio::test]
    async fn a_commit_answered_202_is_sent_again_until_box_creates_the_file() {
        let (outcome, calls) = commit_against(2, 201).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(calls, 3, "two 202s, then the 201");
    }

    /// A session that is still processing after the limit is a failed
    /// upload, never a completed one.
    #[tokio::test]
    async fn a_commit_that_stays_202_fails_after_the_limit() {
        let (outcome, calls) = commit_against(usize::MAX, 201).await;
        assert_eq!(calls, BOX_COMMIT_MAX_ATTEMPTS as usize);
        let Err(ProviderError::TransferFailed(msg)) = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert!(msg.contains("still processing"), "{msg}");
    }

    /// Any other refusal still fails at once, with its status.
    #[tokio::test]
    async fn a_refused_commit_fails_at_once() {
        let (outcome, calls) = commit_against(0, 409).await;
        assert_eq!(calls, 1);
        let Err(ProviderError::TransferFailed(msg)) = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert!(msg.contains("HTTP 409"), "{msg}");
    }

    #[tokio::test]
    async fn commit_sorts_receipts_and_sends_whole_file_digest() {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        use sha1::{Digest, Sha1};
        use std::sync::{Arc, Mutex};

        use axum::{extract::Request, http::StatusCode, routing::post, Router};

        let payload = b"abcdefghijklmnop"; // 16 bytes
        let tmp =
            std::env::temp_dir().join(format!("box-p1-05b-commit-{}.bin", std::process::id()));
        std::fs::write(&tmp, payload).expect("write tmp");

        let expected_sha1 = {
            let mut h = Sha1::new();
            h.update(payload);
            BASE64.encode(h.finalize())
        };

        let captured = Arc::new(Mutex::new(None::<(String, String, serde_json::Value)>));
        let captured_h = Arc::clone(&captured);
        let app = Router::new().route(
            "/commit",
            post(move |req: Request| {
                let captured = Arc::clone(&captured_h);
                async move {
                    let digest = req
                        .headers()
                        .get("Digest")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let auth = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1024 * 1024)
                        .await
                        .unwrap_or_default();
                    let json: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::json!({}));
                    *captured.lock().unwrap() = Some((auth, digest, json));
                    StatusCode::CREATED
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut primary = fixture_connected();
        let meta = BoxMultipartMeta {
            session_id: "sess-commit".into(),
            upload_part_url: format!("http://{addr}/part"),
            commit_url: format!("http://{addr}/commit"),
            total: payload.len() as u64,
            part: 8,
            local_path: tmp.to_string_lossy().into_owned(),
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };
        // Deliberately reverse order so complete must sort.
        let parts = vec![
            UploadedPart {
                part_number: 2,
                etag: serde_json::to_string(&BoxPartReceipt {
                    part_id: "b".into(),
                    offset: 8,
                    size: 8,
                    sha1: "sha-b".into(),
                })
                .unwrap(),
            },
            UploadedPart {
                part_number: 1,
                etag: serde_json::to_string(&BoxPartReceipt {
                    part_id: "a".into(),
                    offset: 0,
                    size: 8,
                    sha1: "sha-a".into(),
                })
                .unwrap(),
            },
        ];
        primary
            .complete_multipart_upload(handle, parts)
            .await
            .expect("complete");

        let (auth, digest, body) = captured.lock().unwrap().clone().expect("captured");
        assert!(auth.starts_with("Bearer "));
        assert_eq!(digest, format!("sha={expected_sha1}"));
        let part_ids: Vec<&str> = body["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["part_id"].as_str().unwrap())
            .collect();
        assert_eq!(part_ids, vec!["a", "b"], "commit body must be part-sorted");

        server.abort();
        let _ = std::fs::remove_file(&tmp);
    }

    /// A file rewritten while its parts are read is not committed: Box checks
    /// the parts against a whole-file SHA-1 computed from the same bytes, so
    /// only the local check can refuse the mixture before the commit.
    #[tokio::test]
    async fn a_file_rewritten_during_a_chunked_upload_is_not_committed() {
        use std::sync::{Arc, Mutex};

        use axum::{extract::Request, routing::post, routing::put, Router};

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, b"AAAAAAAAAAAA").unwrap();
        let parts: Arc<Mutex<u32>> = Arc::default();
        let commits: Arc<Mutex<u32>> = Arc::default();
        let aborts: Arc<Mutex<u32>> = Arc::default();
        let (parts_h, commits_h, rewrite) =
            (Arc::clone(&parts), Arc::clone(&commits), local.clone());
        let aborts_h = Arc::clone(&aborts);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let session_base = base.clone();
        let app = Router::new()
            .route(
                "/files/upload_sessions",
                post(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "sess-rewrite",
                            "part_size": 4,
                            "session_endpoints": {
                                "upload_part": format!("{base}/part"),
                                "commit": format!("{base}/commit")
                            }
                        }))
                    }
                }),
            )
            .route(
                "/part",
                put(move |req: Request| {
                    let parts = Arc::clone(&parts_h);
                    let rewrite = rewrite.clone();
                    async move {
                        let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
                        let first = {
                            let mut parts = parts.lock().unwrap();
                            *parts += 1;
                            *parts == 1
                        };
                        if first {
                            let modified = std::fs::metadata(&rewrite).unwrap().modified().unwrap();
                            std::fs::write(&rewrite, b"BBBBBBBBBBBB").unwrap();
                            std::fs::File::options()
                                .write(true)
                                .open(&rewrite)
                                .unwrap()
                                .set_modified(modified + std::time::Duration::from_secs(5))
                                .unwrap();
                        }
                        axum::Json(serde_json::json!({"part": {"part_id": "p"}}))
                    }
                }),
            )
            .route(
                "/files/upload_sessions/{id}",
                axum::routing::delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let aborts = Arc::clone(&aborts_h);
                        async move {
                            assert_eq!(id, "sess-rewrite");
                            *aborts.lock().unwrap() += 1;
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .route(
                "/commit",
                post(move || {
                    let commits = Arc::clone(&commits_h);
                    async move {
                        *commits.lock().unwrap() += 1;
                        axum::Json(serde_json::json!({"entries": []}))
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut provider = fixture_connected();
        provider.upload_base_override = Some(base.clone());
        let session = reqwest::Client::new()
            .post(format!("{base}/files/upload_sessions"))
            .send()
            .await
            .unwrap();
        let progress = super::super::upload_progress::UploadProgress::new(None, 12);
        let source = super::super::upload_source::UploadSource::observe(local.to_str().unwrap())
            .await
            .unwrap();
        let err = provider
            .chunked_upload_session(session, local.to_str().unwrap(), source, &progress)
            .await
            .expect_err("a rewritten source must not be committed");
        assert!(
            err.to_string()
                .contains(super::super::upload_source::UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
        assert_eq!(*parts.lock().unwrap(), 3, "every part is sent");
        assert_eq!(
            *commits.lock().unwrap(),
            0,
            "the session must not be committed"
        );
        assert_eq!(
            *aborts.lock().unwrap(),
            1,
            "the refused session must be deleted"
        );
        server.abort();
    }

    /// A part the server refuses ends the upload and deletes the session, so
    /// the parts it already holds do not wait for Box to expire it.
    #[tokio::test]
    async fn a_refused_part_deletes_the_chunked_upload_session() {
        use std::sync::{Arc, Mutex};

        use axum::{extract::Request, routing::post, routing::put, Router};

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, b"AAAAAAAAAAAA").unwrap();
        let aborts: Arc<Mutex<u32>> = Arc::default();
        let commits: Arc<Mutex<u32>> = Arc::default();
        let (aborts_h, commits_h) = (Arc::clone(&aborts), Arc::clone(&commits));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let session_base = base.clone();
        let app = Router::new()
            .route(
                "/files/upload_sessions",
                post(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "sess-refused",
                            "part_size": 4,
                            "session_endpoints": {
                                "upload_part": format!("{base}/part"),
                                "commit": format!("{base}/commit")
                            }
                        }))
                    }
                }),
            )
            .route(
                "/part",
                put(|req: Request| async move {
                    let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
                    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "no")
                }),
            )
            .route(
                "/files/upload_sessions/{id}",
                axum::routing::delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let aborts = Arc::clone(&aborts_h);
                        async move {
                            assert_eq!(id, "sess-refused");
                            *aborts.lock().unwrap() += 1;
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .route(
                "/commit",
                post(move || {
                    let commits = Arc::clone(&commits_h);
                    async move {
                        *commits.lock().unwrap() += 1;
                        axum::Json(serde_json::json!({"entries": []}))
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut provider = fixture_connected();
        provider.upload_base_override = Some(base.clone());
        let session = reqwest::Client::new()
            .post(format!("{base}/files/upload_sessions"))
            .send()
            .await
            .unwrap();
        let progress = super::super::upload_progress::UploadProgress::new(None, 12);
        let source = super::super::upload_source::UploadSource::observe(local.to_str().unwrap())
            .await
            .unwrap();
        let err = provider
            .chunked_upload_session(session, local.to_str().unwrap(), source, &progress)
            .await
            .expect_err("a refused part fails the upload");
        assert!(err.to_string().contains("Chunk upload failed"), "{err}");
        assert_eq!(*aborts.lock().unwrap(), 1, "the session must be deleted");
        assert_eq!(*commits.lock().unwrap(), 0, "nothing is committed");
        server.abort();
    }

    /// A commit Box refuses deletes the session too, so the parts it holds do
    /// not wait for Box to expire it.
    #[tokio::test]
    async fn a_refused_commit_deletes_the_chunked_upload_session() {
        use std::sync::{Arc, Mutex};

        use axum::{extract::Request, routing::post, routing::put, Router};

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, b"AAAAAAAAAAAA").unwrap();
        let aborts: Arc<Mutex<u32>> = Arc::default();
        let aborts_h = Arc::clone(&aborts);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let session_base = base.clone();
        let app = Router::new()
            .route(
                "/files/upload_sessions",
                post(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "id": "sess-commit",
                            "part_size": 4,
                            "session_endpoints": {
                                "upload_part": format!("{base}/part"),
                                "commit": format!("{base}/commit")
                            }
                        }))
                    }
                }),
            )
            .route(
                "/part",
                put(|req: Request| async move {
                    let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
                    axum::Json(serde_json::json!({"part": {"part_id": "p"}}))
                }),
            )
            .route(
                "/files/upload_sessions/{id}",
                axum::routing::delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let aborts = Arc::clone(&aborts_h);
                        async move {
                            assert_eq!(id, "sess-commit");
                            *aborts.lock().unwrap() += 1;
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .route(
                "/commit",
                post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "no") }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut provider = fixture_connected();
        provider.upload_base_override = Some(base.clone());
        let session = reqwest::Client::new()
            .post(format!("{base}/files/upload_sessions"))
            .send()
            .await
            .unwrap();
        let progress = super::super::upload_progress::UploadProgress::new(None, 12);
        let source = super::super::upload_source::UploadSource::observe(local.to_str().unwrap())
            .await
            .unwrap();
        let err = provider
            .chunked_upload_session(session, local.to_str().unwrap(), source, &progress)
            .await
            .expect_err("a refused commit fails the upload");
        assert!(err.to_string().contains("Box commit failed"), "{err}");
        assert_eq!(*aborts.lock().unwrap(), 1, "the session must be deleted");
        server.abort();
    }

    #[tokio::test]
    async fn abort_hits_session_delete_url_best_effort() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        use axum::{http::StatusCode, routing::delete, Router};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_h = Arc::clone(&hits);
        let app = Router::new().route(
            "/files/upload_sessions/{id}",
            delete(
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let hits = Arc::clone(&hits_h);
                    async move {
                        assert_eq!(id, "sess-abort");
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut primary = fixture_connected();
        primary.upload_base_override = Some(format!("http://{addr}"));
        let meta = BoxMultipartMeta {
            session_id: "sess-abort".into(),
            upload_part_url: format!("http://{addr}/part"),
            commit_url: format!("http://{addr}/commit"),
            total: 1024,
            part: 1024,
            local_path: "/tmp/x.bin".into(),
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };
        primary.abort_multipart_upload(handle).await.expect("abort");
        // Give the best-effort request a moment.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn server_part_size_mismatch_is_fail_closed_on_handle_gate() {
        // begin_multipart_upload compares session part_size to the advertised
        // 8 MiB plan. Construct the mismatch branch directly: a meta with a
        // non-8-MiB part would be rejected if returned by open_session.
        // Unit-level: the constant and the error message shape stay honest.
        assert_eq!(BOX_ADVERTISED_PART_SIZE, 8 * 1024 * 1024);
        let bad = 4 * 1024 * 1024u64;
        let err = ProviderError::TransferFailed(format!(
            "Box server returned part_size {} but the runner expects {}; \
             cannot proceed without runner re-shaping (out-of-scope for S2)",
            bad, BOX_ADVERTISED_PART_SIZE
        ));
        let msg = err.to_string();
        assert!(msg.contains("part_size"));
        assert!(msg.contains(&BOX_ADVERTISED_PART_SIZE.to_string()));
    }

    #[tokio::test]
    async fn begin_rejects_server_part_size_mismatch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        use axum::{http::StatusCode, routing::delete, routing::post, Router};

        let abort_hits = Arc::new(AtomicUsize::new(0));
        let abort_hits_h = Arc::clone(&abort_hits);
        let app = Router::new()
            .route(
                "/files/upload_sessions",
                post(|| async {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "id": "sess-mismatch",
                            "part_size": 4 * 1024 * 1024,
                            "session_endpoints": {
                                "upload_part": "http://127.0.0.1/part",
                                "commit": "http://127.0.0.1/commit"
                            }
                        })),
                    )
                }),
            )
            .route(
                "/files/upload_sessions/{id}",
                delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let abort_hits = Arc::clone(&abort_hits_h);
                        async move {
                            assert_eq!(id, "sess-mismatch");
                            abort_hits.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut primary = fixture_connected();
        primary.upload_base_override = Some(format!("http://{addr}"));
        // open_chunked_upload_session resolves parent folder via API unless
        // the path is root. Use root path so resolve_folder_id hits cache.
        let err = primary
            .begin_multipart_upload(
                "/mismatch.bin",
                BOX_ADVERTISED_PART_SIZE * 2,
                None,
                Some("/tmp/local.bin"),
            )
            .await
            .expect_err("must fail closed on part_size mismatch");
        let msg = err.to_string();
        assert!(
            msg.contains("part_size") || msg.contains("runner expects"),
            "unexpected error: {msg}"
        );
        assert_eq!(
            abort_hits.load(Ordering::SeqCst),
            1,
            "a rejected server part size must clean up the opened session"
        );

        server.abort();
    }

    #[test]
    fn clone_multipart_worker_helper_returns_some_only_when_connected() {
        use crate::transfer_multipart::clone_multipart_worker;

        let disconnected = BoxProvider::new(demo_cfg());
        assert!(clone_multipart_worker(&disconnected).is_none());
        let connected = fixture_connected();
        assert!(clone_multipart_worker(&connected).is_some());
    }

    #[tokio::test]
    async fn one_part_failure_leaves_sibling_worker_usable() {
        use axum::{extract::Request, http::StatusCode, routing::put, Router};

        let app = Router::new().route(
            "/part",
            put(|req: Request| async move {
                let range = req
                    .headers()
                    .get("Content-Range")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let offset = range
                    .strip_prefix("bytes ")
                    .and_then(|s| s.split('-').next())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let _ = axum::body::to_bytes(req.into_body(), 64 * 1024).await;
                if offset == 1024 {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"error": "boom"})),
                    )
                } else {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "part": {
                                "part_id": "ok",
                                "offset": offset,
                                "size": 8,
                                "sha1": "x"
                            }
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let primary = fixture_connected();
        let meta = BoxMultipartMeta {
            session_id: "sess-fail".into(),
            upload_part_url: format!("http://{addr}/part"),
            commit_url: format!("http://{addr}/commit"),
            total: 2048,
            part: 1024,
            local_path: "/tmp/x.bin".into(),
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };
        let mut w1 = primary.clone_for_transfer().unwrap();
        let mut w2 = primary.clone_for_transfer().unwrap();
        let ok = w1.upload_part(&handle, 1, vec![1u8; 8]).await;
        let err = w2.upload_part(&handle, 2, vec![2u8; 8]).await;
        assert!(ok.is_ok());
        assert!(err.is_err());
        assert!(primary.is_connected());
        server.abort();
    }

    /// Box lists only past versions; the versions dialog reads row 0 as the
    /// current one, so the file itself comes first.
    #[test]
    fn box_versions_come_back_after_the_file_itself() {
        let listed: super::BoxVersionCollection = serde_json::from_str(
            r#"{"entries":[
                {"id":"11","type":"file_version","size":8,"modified_at":"2026-11-16T15:00:00-08:00"},
                {"id":"12","type":"file_version","size":12,"modified_at":"2026-11-16T15:01:00-08:00"}
            ]}"#,
        )
        .expect("parse");
        let mut file = super::RemoteEntry::directory("v.txt".into(), "/v.txt".into());
        file.is_dir = false;
        file.size = 16;
        let versions = super::versions_in_dialog_order(listed, &file, "55", None);
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["55:current", "12", "11"]);
        assert_eq!(versions[0].size, 16);
    }

    /// A Stop pressed while the copy still looks things up sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.starts_with("POST") {
                fixture::reply(200, r#"{"type":"file","id":"12","name":"b.txt"}"#)
            } else {
                fixture::reply(200, r#"{"total_count":1,"offset":0,"limit":1000,"entries":[{"type":"file","id":"11","name":"a.txt"}]}"#)
            }
        })
        .await;
        let mut provider = fixture_connected();
        provider.api_base_override = Some(base);
        for (stop_on, copies) in [(None, 1), (Some("GET"), 0)] {
            seen.stop_on(stop_on);
            let copy = provider.server_side_copy("/a.txt", "/b.txt");
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert_eq!(seen.count("POST"), copies, "{outcome:?}");
            assert_eq!(outcome.is_ok(), copies == 1, "{outcome:?}");
            if copies == 0 {
                assert!(
                    matches!(outcome, Err(ProviderError::Cancelled)),
                    "{outcome:?}"
                );
            }
        }
    }
}
