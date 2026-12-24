//! OneDrive Storage Provider
//!
//! Implements StorageProvider for Microsoft OneDrive using the Microsoft Graph API.
//! Uses OAuth2 for authentication.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use std::collections::HashMap;
use tracing::{info, warn};

use super::{
    oauth2::{OAuth2Manager, OAuthConfig, OAuthProvider},
    sanitize_api_error, MultipartHandle, ProviderConfig, ProviderError, ProviderType, RemoteEntry,
    ShareLinkCapabilities, ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider,
    UploadedPart,
};

/// Microsoft Graph API base URL
const GRAPH_API_BASE: &str = "https://graph.microsoft.com/v1.0";

/// The key a path has in the shortcut and plain-folder caches: Graph paths
/// are case-insensitive, so `Shared` and `shared` are one folder. Drive and
/// item ids, the values, keep their case.
fn shortcut_key(path: &str) -> String {
    path.trim_matches('/').to_lowercase()
}

/// The first as many segments of `clean` as `root` has: a cached folder in
/// the caller's spelling (lowercasing can change a segment's byte length, so
/// the prefix is counted in segments, not bytes).
fn same_depth_prefix(clean: &str, root: &str) -> String {
    let depth = root.split('/').count();
    clean.split('/').take(depth).collect::<Vec<_>>().join("/")
}

/// Threshold above which the legacy `upload()` switches to the resumable
/// upload session path; below this the simple PUT covers the file. The
/// shaped-graph runner uses the same threshold via `multipart_threshold`
/// so single-PUT files keep the legacy path.
const ONEDRIVE_SESSION_THRESHOLD: u64 = 4 * 1024 * 1024;

/// Microsoft Graph requires each chunk (except the last) to be a multiple
/// of 320 KiB. 10 MiB = 32 × 320 KiB stays the recommended size at a
/// reasonable round-trip count for typical file sizes. The runner may emit
/// a slightly smaller last part; Graph accepts that as long as the closing
/// PUT covers the final byte.
const ONEDRIVE_MULTIPART_PART_SIZE: u64 = 10 * 1024 * 1024;

/// Opaque metadata threaded through `MultipartHandle.upload_id` for the
/// OneDrive resumable session multipart trait. Carries the per-session URL
/// plus `total_size` / `part_size` so `upload_part` rebuilds the
/// `Content-Range` header from `part_number` alone.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
struct OneDriveMultipartMeta {
    url: String,
    total: u64,
    part: u64,
    /// The local file's date, set when the session completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified: Option<String>,
    /// The session's destination, resolved when it opened: the current folder
    /// can change before it completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
}

impl OneDriveMultipartMeta {
    fn encode(&self) -> String {
        serde_json::to_string(self).expect("OneDriveMultipartMeta is always serializable")
    }

    fn decode(s: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(s)
            .map_err(|e| ProviderError::Other(format!("Invalid OneDrive multipart handle: {}", e)))
    }
}

/// The runner uses `preferred_chunk_size` verbatim as the per-part byte
/// length, so the handle simply mirrors the advertised value.
/// `ONEDRIVE_MULTIPART_PART_SIZE = 10 MiB = 32 × 320 KiB` satisfies
/// the Graph API contract that every non-final chunk be a multiple of
/// 320 KiB.
fn onedrive_runner_part_size(total_size: u64) -> u64 {
    if total_size == 0 {
        return 0;
    }
    ONEDRIVE_MULTIPART_PART_SIZE
}

/// T-DEBT-05 S1-T02d: Microsoft Graph (OneDrive) returns 429 and 503 with a
/// standard `Retry-After` header in seconds form. As a fallback when the
/// header is absent, Graph occasionally exposes `X-RateLimit-Reset` (epoch
/// UTC seconds) which we convert into a delta against the local clock.
fn onedrive_is_rate_limited(status: u16) -> bool {
    status == 429 || status == 503
}

/// Compute the marker substring for a OneDrive rate-limit response.
/// Reads the standard `Retry-After` header first; falls back to
/// `X-RateLimit-Reset` (epoch UTC seconds) if the primary header is
/// missing. Pure-fn body: the call site does the I/O of capturing both
/// header values from the live response.
fn onedrive_retry_marker_tail(
    status: u16,
    retry_header: Option<&str>,
    reset_header: Option<&str>,
    now_epoch_secs: u64,
) -> Option<String> {
    if !onedrive_is_rate_limited(status) {
        return None;
    }
    let hint = retry_header
        .and_then(super::retry_after::parse_retry_after_seconds)
        .or_else(|| {
            reset_header
                .and_then(|raw| super::retry_after::parse_x_ratelimit_reset(raw, now_epoch_secs))
        })?;
    Some(crate::transfer_dag::adaptive::embed_retry_after_marker(
        hint.as_secs(),
    ))
}

/// Build a `ProviderError::Other` from a failed OneDrive HTTP response,
/// appending the Retry-After marker when the response is a throttle
/// signal. The `context_prefix` is prepended verbatim.
/// Microsoft Graph exposes no endpoint for the OneDrive Personal recycle bin.
/// `/me/drive/special/deleted/children` is the shape that works on business
/// drives, and a personal drive answers it with 400 `invalidRequest: The
/// special folder identifier isn't valid`: not a bad token, not a bad path,
/// the bin is simply not addressable through the API for that account kind
/// (#397). Recognised on the status plus that message, never on the drive
/// type alone: a personal tenant where the endpoint does work keeps working.
///
/// The error is `NotSupported` rather than `Other` so the trash surface
/// reports a limit rather than a failure, and the message says where the bin
/// still is: the OneDrive website, which empties it on its own after 30 days.
fn recycle_bin_not_exposed(
    status: reqwest::StatusCode,
    body: &str,
    drive_type: Option<&str>,
) -> Option<ProviderError> {
    if status != reqwest::StatusCode::BAD_REQUEST {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = parsed["error"]["code"].as_str().unwrap_or_default();
    let message = parsed["error"]["message"].as_str().unwrap_or_default();
    if code != "invalidRequest" || !message.contains("special folder identifier") {
        return None;
    }
    let kind = match drive_type {
        Some("personal") => "This OneDrive Personal account",
        Some(other) => return Some(ProviderError::NotSupported(format!(
            "Microsoft Graph does not expose the recycle bin of this OneDrive ({other}) drive, so AeroFTP cannot list, restore or purge it here. Use the Recycle bin on the OneDrive website instead."
        ))),
        None => "This OneDrive account",
    };
    Some(ProviderError::NotSupported(format!(
        "{kind} does not expose its recycle bin through Microsoft Graph, so AeroFTP cannot list, restore or purge it here. Use the Recycle bin on onedrive.live.com instead; Microsoft empties it on its own after 30 days."
    )))
}

/// Shortcuts asked at once while a folder is listed: a folder of many empty
/// shortcuts must not wait for them one by one.
const SHORTCUT_PROBES: usize = 8;

/// How long a listing waits for one such ask. A target that stalls stays a
/// folder, and a walk that lists it reports what it finds: one slow shortcut
/// does not hold up the listing of its parent.
const SHORTCUT_PROBE_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(5)
};

/// The answer Graph gives for the children of a Personal Vault. Recognised on
/// the code and the message: another 400 is a failure, and a walk must not skip
/// a folder for it.
fn object_handle_is_invalid(body: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    parsed["error"]["code"].as_str() == Some("invalidRequest")
        && parsed["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("ObjectHandle is Invalid"))
}

/// The id of the item an upload's answer names (Graph answers the
/// DriveItem it wrote), or None for an answer without one.
async fn uploaded_item_id(response: reqwest::Response) -> Option<String> {
    let body = super::version_listing_text(response).await.ok()?;
    let item: serde_json::Value = serde_json::from_str(&body).ok()?;
    item.get("id")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

async fn onedrive_error_from_response(
    response: reqwest::Response,
    context_prefix: &str,
) -> ProviderError {
    let status = response.status();
    let retry_header = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let reset_header = response
        .headers()
        .get("X-RateLimit-Reset")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let text = response.text().await.unwrap_or_default();
    let mut msg = format!(
        "{} {}: {}",
        context_prefix,
        status,
        sanitize_api_error(&text)
    );
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(tail) = onedrive_retry_marker_tail(
        status.as_u16(),
        retry_header.as_deref(),
        reset_header.as_deref(),
        now_epoch,
    ) {
        msg.push_str(&tail);
    }
    ProviderError::Other(msg)
}

/// OneDrive item metadata (fields needed for API response deserialization)
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileSystemInfo {
    last_modified_date_time: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct DriveItem {
    id: String,
    name: String,
    #[serde(default)]
    size: u64,
    last_modified_date_time: Option<String>,
    /// The date of the file itself, which an upload can set. The item's own
    /// date above is when OneDrive stored it.
    #[serde(default)]
    file_system_info: Option<FileSystemInfo>,
    #[serde(default)]
    folder: Option<FolderFacet>,
    #[serde(default)]
    file: Option<FileFacet>,
    #[serde(default)]
    parent_reference: Option<ParentReference>,
    #[serde(rename = "@microsoft.graph.downloadUrl")]
    download_url: Option<String>,
    /// Set on a shortcut ("Add shortcut to My files") or a shared folder:
    /// the item itself lives in another drive, and Graph creates, lists and
    /// reads under it only through that drive (#368, Ehud: a mkdir under
    /// such an id answered `itemNotFound`).
    #[serde(default)]
    remote_item: Option<RemoteItemFacet>,
}

/// The `remoteItem` facet: where a shortcut or shared item really lives.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RemoteItemFacet {
    id: String,
    #[serde(default)]
    folder: Option<FolderFacet>,
    #[serde(default)]
    parent_reference: Option<ParentReference>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct FolderFacet {
    child_count: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct FileFacet {
    mime_type: Option<String>,
    #[serde(default)]
    hashes: Option<HashesFacet>,
}

/// Microsoft Graph `file.hashes`. `quickXorHash` is Microsoft's
/// proprietary algorithm (base64), NOT a SHA: it is exposed under its
/// own `quickxor` key, never aliased to sha1/sha256. Presence varies
/// by account type (personal vs business).
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct HashesFacet {
    #[serde(default)]
    sha1_hash: Option<String>,
    #[serde(default)]
    sha256_hash: Option<String>,
    #[serde(default)]
    quick_xor_hash: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct ParentReference {
    drive_id: Option<String>,
    id: Option<String>,
    path: Option<String>,
}

/// List children response
#[derive(Debug, Deserialize)]
struct ChildrenResponse {
    value: Vec<DriveItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
}

/// OneDrive provider configuration
#[derive(Debug, Clone)]
pub struct OneDriveConfig {
    pub client_id: String,
    pub client_secret: String,
}

impl OneDriveConfig {
    pub fn new(client_id: &str, client_secret: &str) -> Self {
        Self {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
        }
    }

    #[allow(dead_code)]
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let client_id = config
            .extra
            .get("client_id")
            .ok_or_else(|| ProviderError::Other("Missing client_id".to_string()))?;
        let client_secret = config
            .extra
            .get("client_secret")
            .ok_or_else(|| ProviderError::Other("Missing client_secret".to_string()))?;

        Ok(Self::new(client_id, client_secret))
    }
}

/// OneDrive Storage Provider
pub struct OneDriveProvider {
    config: OneDriveConfig,
    oauth_manager: OAuth2Manager,
    client: reqwest::Client,
    connected: bool,
    current_path: String,
    current_item_id: String,
    /// Shortcuts and shared folders met so far: path ([`shortcut_key`]: no
    /// leading or trailing slash, lowercased) -> (drive id, item id) of the
    /// folder they stand for. Every
    /// address under one of these paths goes to that drive.
    remote_roots: std::sync::RwLock<HashMap<String, (String, String)>>,
    /// Folders already looked up and found not to be shortcuts, by
    /// [`shortcut_key`].
    plain_folders: std::sync::RwLock<std::collections::HashSet<String>>,
    /// Authenticated user email
    account_email: Option<String>,
    account_id: Option<String>,
    drive_id: Option<String>,
    /// Graph `driveType` from `/me/drive` at connect: `personal`, `business`
    /// or `documentLibrary`. Names the account kind in the recycle-bin
    /// limit below, so the message says which kind of OneDrive this is.
    drive_type: Option<String>,
    /// Server profile identifier owning these OAuth tokens. Empty when the
    /// caller has not bound a profile (legacy singleton key path). Issue #214.
    profile_id: String,
    /// KE-B3.1: When true, every successful `upload` / `resume_upload`
    /// triggers a best-effort sweep that DELETEs every previous version of
    /// the resulting drive item. Mitigates the OneDrive Personal "quota
    /// inflation from auto-versioning" issue where each modify spawns a
    /// new version that counts against the user's storage quota. Errors
    /// during the sweep are logged but never propagated to the caller so
    /// the upload itself still reports success.
    no_versions: bool,
    /// KE-B3.2: Override for the Microsoft Graph `$top` query parameter on
    /// `/children` listing endpoints (server default ~200). Bigger pages
    /// reduce round trips on large folders; smaller pages help under
    /// throttling. `None` = let the server pick.
    list_chunk_override: Option<u32>,
    /// KE-B3.3: Override the canned `scope` field on `createLink` for
    /// share-link creation. Typical values: `anonymous` (default),
    /// `organization`, `users`. Validation is permissive: Graph rejects
    /// unknown scopes at the API level.
    link_scope_override: Option<String>,
    /// The times a server-side copy's monitor is followed by.
    monitor_pace: MonitorPace,
    /// Scheme and host of a local Graph double, in tests.
    #[cfg(test)]
    api_origin_override: Option<String>,
    /// Bearer token for the double, instead of the OAuth manager's.
    #[cfg(test)]
    test_access_token: Option<String>,
    /// How many times the authorization header was read.
    #[cfg(test)]
    test_token_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// Characters a OneDrive name cannot hold.
const RESERVED_NAME_CHARS: &[char] = &['"', '*', ':', '<', '>', '?', '\\', '|'];

impl OneDriveProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: OneDriveConfig) -> Self {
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
            current_item_id: "root".to_string(),
            remote_roots: std::sync::RwLock::new(HashMap::new()),
            plain_folders: std::sync::RwLock::new(std::collections::HashSet::new()),
            account_email: None,
            account_id: None,
            drive_id: None,
            drive_type: None,
            profile_id: String::new(),
            no_versions: false,
            list_chunk_override: None,
            link_scope_override: None,
            monitor_pace: COPY_MONITOR_PACE,
            #[cfg(test)]
            api_origin_override: None,
            #[cfg(test)]
            test_access_token: None,
            #[cfg(test)]
            test_token_reads: Default::default(),
        }
    }

    /// `GRAPH_API_BASE`, pointed at a local double in tests.
    fn graph_api(&self) -> String {
        #[cfg(test)]
        if let Some(origin) = &self.api_origin_override {
            return format!("{origin}/v1.0");
        }
        GRAPH_API_BASE.to_string()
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

    /// Maximum value accepted by Microsoft Graph for the `$top` query
    /// parameter on `/children`. Values above this trigger HTTP 400.
    pub const LIST_CHUNK_MAX: u32 = 999;
    /// Minimum sensible `$top` value. Anything below this defeats the
    /// purpose of paging and just inflates round-trip count.
    pub const LIST_CHUNK_MIN: u32 = 1;

    /// KE-B3.1: Toggle the post-upload version sweep. When enabled, after
    /// every successful `upload` / `resume_upload` the provider lists the
    /// drive item's versions and DELETEs every entry whose id is NOT
    /// `current`. Errors are swallowed with a warning log so the upload
    /// itself still reports success.
    pub fn set_no_versions(&mut self, enabled: bool) {
        self.no_versions = enabled;
    }

    /// KE-B3.2: Override the Graph `$top` paging size for `/children`.
    /// Clamped to `[LIST_CHUNK_MIN, LIST_CHUNK_MAX]`. Passing `None`
    /// removes the override (server picks default).
    pub fn set_list_chunk(&mut self, chunk: Option<u32>) {
        self.list_chunk_override =
            chunk.map(|c| c.clamp(Self::LIST_CHUNK_MIN, Self::LIST_CHUNK_MAX));
    }

    /// KE-B3.3: Set the share-link scope. Typical values: `anonymous`,
    /// `organization`, `users`. Whitespace-only strings normalise to None.
    pub fn set_link_scope(&mut self, scope: Option<String>) {
        self.link_scope_override = scope.filter(|s| !s.trim().is_empty());
    }

    /// Resolved share-link scope: runtime override, else the legacy
    /// hardcoded `anonymous` (preserves pre-K2 behaviour).
    fn effective_link_scope(&self) -> &str {
        self.link_scope_override.as_deref().unwrap_or("anonymous")
    }

    /// Resolved `$top` query parameter for `/children`. Returns the
    /// override when set, else `None` (server default).
    fn effective_list_chunk(&self) -> Option<u32> {
        self.list_chunk_override
    }

    /// KE-B3.1 sweep: list versions, DELETE all entries whose id is not
    /// `current`. Best-effort: 4xx / 5xx are logged at WARN and swallowed
    /// so the upload caller still sees success.
    async fn purge_old_versions(&mut self, item_id: &str) {
        let url = format!("{}/versions", self.api_item(item_id));
        let response = match self
            .client
            .get(&url)
            .header(
                AUTHORIZATION,
                match self.auth_header().await {
                    Ok(h) => h,
                    Err(e) => {
                        warn!("onedrive purge_old_versions: auth header failed: {}", e);
                        return;
                    }
                },
            )
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("onedrive purge_old_versions: list request failed: {}", e);
                return;
            }
        };
        if !response.status().is_success() {
            let status = response.status();
            let body = super::version_listing_text(response)
                .await
                .unwrap_or_default();
            warn!(
                "onedrive purge_old_versions: list returned {} for item {}: {}",
                status,
                item_id,
                sanitize_api_error(&body)
            );
            return;
        }

        #[derive(Deserialize)]
        struct VersionRow {
            id: String,
        }
        #[derive(Deserialize)]
        struct VersionList {
            value: Vec<VersionRow>,
        }
        let list: VersionList = match response.json().await {
            Ok(l) => l,
            Err(e) => {
                warn!(
                    "onedrive purge_old_versions: parse failed for item {}: {}",
                    item_id,
                    super::json_decode_error(&e).unwrap_or_else(|| e.without_url().to_string())
                );
                return;
            }
        };

        let mut deleted = 0u32;
        let mut failed = 0u32;
        // Microsoft Graph returns versions sorted newest-first. The newest
        // entry IS the current version (the just-uploaded content) and the
        // server returns 400 "You cannot delete the current version." if we
        // try to remove it. Skip index 0 explicitly to avoid the spurious
        // round trip. The legacy literal id "current" guard stays as
        // belt-and-braces in case a different Graph dialect surfaces it.
        for (idx, v) in list.value.iter().enumerate() {
            if idx == 0 || v.id == "current" {
                continue;
            }
            let del_url = format!("{}/versions/{}", self.api_item(item_id), v.id);
            let auth = match self.auth_header().await {
                Ok(h) => h,
                Err(e) => {
                    warn!(
                        "onedrive purge_old_versions: auth refresh failed mid-sweep: {}",
                        e
                    );
                    return;
                }
            };
            match self
                .client
                .delete(&del_url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() || r.status().as_u16() == 204 => {
                    deleted += 1;
                }
                Ok(r) => {
                    failed += 1;
                    let s = r.status();
                    let b = super::version_listing_text(r).await.unwrap_or_default();
                    warn!(
                        "onedrive purge_old_versions: DELETE version {} returned {}: {}",
                        v.id,
                        s,
                        sanitize_api_error(&b)
                    );
                }
                Err(e) => {
                    failed += 1;
                    warn!(
                        "onedrive purge_old_versions: DELETE version {} failed: {}",
                        v.id, e
                    );
                }
            }
        }
        if deleted > 0 || failed > 0 {
            info!(
                "onedrive purge_old_versions on {}: deleted={}, failed={}",
                item_id, deleted, failed
            );
        }
    }

    /// Get OAuth config
    fn oauth_config(&self) -> OAuthConfig {
        OAuthConfig::onedrive(&self.config.client_id, &self.config.client_secret)
            .with_profile_id(&self.profile_id)
    }

    /// Get authorization header
    async fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        use secrecy::ExposeSecret;
        #[cfg(test)]
        if let Some(token) = &self.test_access_token {
            self.test_token_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|e| ProviderError::Other(format!("Invalid token: {}", e)));
        }
        let token = self
            .oauth_manager
            .get_valid_token(&self.oauth_config())
            .await?;
        HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
            .map_err(|e| ProviderError::Other(format!("Invalid token: {}", e)))
    }

    /// Check if authenticated
    pub fn is_authenticated(&self) -> bool {
        self.oauth_manager
            .has_tokens(OAuthProvider::OneDrive, &self.profile_id)
    }

    /// Build path for Graph API: encode each path segment individually
    /// (encoding the full path would corrupt '/' separators)
    fn api_path(&self, path: &str) -> String {
        let clean = path.trim_matches('/');
        // Only what lies UNDER a shortcut goes to its target's drive: the
        // shortcut's own path still names the shortcut, in the drive it is in.
        if let Some((root, drive_id, item_id)) = self.remote_root_above(clean) {
            let base = format!("{}/drives/{}/items/{}", self.graph_api(), drive_id, item_id);
            let rest = clean[root.len()..].trim_start_matches('/');
            return format!("{}:/{}", base, Self::encode_path_segments(rest));
        }
        if clean.is_empty() {
            format!("{}/me/drive/root", self.graph_api())
        } else {
            let encoded = Self::encode_path_segments(clean);
            format!("{}/me/drive/root:/{}", self.graph_api(), encoded)
        }
    }

    /// The deepest shortcut or shared folder that `clean` (a path without
    /// leading or trailing slash) is, or lies under: its path, and the drive
    /// id and item id of its target.
    fn remote_root_of(&self, clean: &str) -> Option<(String, String, String)> {
        self.deepest_remote_root(clean, true)
    }

    /// The deepest shortcut or shared folder that `clean` lies strictly
    /// under, never `clean` itself.
    fn remote_root_above(&self, clean: &str) -> Option<(String, String, String)> {
        self.deepest_remote_root(clean, false)
    }

    fn deepest_remote_root(
        &self,
        clean: &str,
        include_self: bool,
    ) -> Option<(String, String, String)> {
        // Graph paths are case-insensitive: `/shared/x` lies under the
        // shortcut learned as `Shared`. The root answered is `clean`'s own
        // prefix, so the rest of the path keeps the caller's spelling.
        let key = shortcut_key(clean);
        let roots = self.remote_roots.read().unwrap_or_else(|e| e.into_inner());
        roots
            .iter()
            .map(|(root, target)| (shortcut_key(root), target))
            .filter(|(root, _)| {
                (include_self && key == *root)
                    || key
                        .strip_prefix(root.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|(root, _)| root.len())
            .map(|(root, (drive, item))| {
                (same_depth_prefix(clean, &root), drive.clone(), item.clone())
            })
    }

    /// Take a fetched item into this provider's addressing. A shortcut is
    /// recorded as a remote root at `path`, so everything under it goes to
    /// the drive its target lives in; the shortcut itself keeps its own id,
    /// so deleting, renaming or sharing it acts on the shortcut and never on
    /// the folder it points to, and it takes the target's folder facet. An
    /// item read from another drive (`drive`) gets a `drive/item` id, which
    /// [`Self::api_item`] routes to that drive.
    fn adopt_item(&self, item: &mut DriveItem, path: Option<&str>, drive: Option<&str>) {
        if let Some(remote) = item.remote_item.take() {
            let remote_drive = remote
                .parent_reference
                .as_ref()
                .and_then(|r| r.drive_id.clone());
            if let (Some(remote_drive), Some(path)) = (remote_drive, path) {
                self.remote_roots
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(shortcut_key(path), (remote_drive, remote.id));
            }
            if item.folder.is_none() {
                item.folder = remote.folder;
            }
        }
        if let Some(drive) = drive {
            if !item.id.contains('/') {
                item.id = format!("{}/{}", drive, item.id);
            }
        }
    }

    /// Forget what this session cached on the way to `path`: the
    /// shortcuts and the plain folders of the path and of every folder above
    /// it. A version action reads its file live through them: a shortcut
    /// cached before another client removed it still sends the path to the
    /// drive it pointed to, and a folder known to be plain hides a shortcut
    /// made under its name since.
    fn forget_the_way_to(&mut self, path: &str) {
        super::forget_cached_ancestors(
            self.remote_roots
                .get_mut()
                .unwrap_or_else(|e| e.into_inner()),
            path,
        );
        self.plain_folders
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|folder| !super::is_on_the_way_to(folder, path));
    }

    /// Forget what this session learned about `clean` and everything under
    /// it, under any capitalization: the shortcuts and the plain folders. Called once the item was moved or deleted, so a folder
    /// made again under the same name is looked up afresh.
    fn forget_subtree(&mut self, clean: &str) {
        super::forget_cached_subtree_ignoring_case(
            self.remote_roots
                .get_mut()
                .unwrap_or_else(|e| e.into_inner()),
            clean,
        );
        let path = clean.trim_end_matches('/').to_lowercase();
        let below = format!("{path}/");
        self.plain_folders
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|folder| {
                let folder = folder.to_lowercase();
                folder != path && !folder.starts_with(&below)
            });
    }

    /// The `parentReference` that names folder `id` in a copy or a move.
    fn parent_reference_of(id: &str) -> serde_json::Value {
        match id.split_once('/') {
            Some((drive, item)) => serde_json::json!({ "driveId": drive, "id": item }),
            None => serde_json::json!({ "id": id }),
        }
    }

    /// Encode each segment of a path individually, preserving '/' separators
    fn encode_path_segments(path: &str) -> String {
        path.split('/')
            .map(|seg| urlencoding::encode(seg))
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Build path for item ID
    /// An item's own contents: Graph answers `/content` with a redirect to
    /// a pre-authenticated URL, fetched without the token, or with the body.
    async fn item_content(&self, item_id: &str) -> Result<reqwest::Response, ProviderError> {
        let url = format!("{}/content", self.api_item(item_id));
        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        let response =
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get("Location")
                    .and_then(|h| h.to_str().ok())
                    .map(String::from)
                    .ok_or_else(|| ProviderError::Other("No download URL".to_string()))?;
                self.client.get(&location).send().await.map_http_err(|e| {
                    ProviderError::ConnectionFailed(e.without_url().to_string())
                })?
            } else {
                response
            };
        if !response.status().is_success() {
            return Err(onedrive_error_from_response(response, "Download failed").await);
        }
        Ok(response)
    }

    /// The ids of the item's permissions that are sharing links.
    async fn link_permission_ids(&self, item_id: &str) -> Result<Vec<String>, ProviderError> {
        #[derive(Deserialize)]
        struct Permission {
            id: String,
            #[serde(default)]
            link: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        struct Permissions {
            #[serde(default)]
            value: Vec<Permission>,
            #[serde(default, rename = "@odata.nextLink")]
            next: Option<String>,
        }
        let response = self
            .client
            .get(format!("{}/permissions", self.api_item(item_id)))
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::Other(format!(
                "Failed to read the item's share links: {status}"
            )));
        }
        let page: Permissions = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Failed to parse response: {}", e)))?;
        // Part of the links cannot say a link is new.
        if page.next.is_some() {
            return Err(ProviderError::Other(
                "OneDrive listed the item's share links only in part, so no restricted link is made"
                    .to_string(),
            ));
        }
        Ok(page
            .value
            .into_iter()
            .filter(|permission| permission.link.is_some())
            .map(|permission| permission.id)
            .collect())
    }

    /// Whether permission `permission_id` of the item has a password, and
    /// its expiry, as Graph states them when the permission is read.
    async fn link_permission_settings(
        &self,
        item_id: &str,
        permission_id: &str,
    ) -> Result<(Option<bool>, Option<String>), ProviderError> {
        #[derive(Deserialize)]
        struct Permission {
            #[serde(default, rename = "hasPassword")]
            has_password: Option<bool>,
            #[serde(default, rename = "expirationDateTime")]
            expiration: Option<String>,
        }
        // An id can be base64 (`+`, `/`, `=`): one path segment, encoded.
        let response = self
            .client
            .get(format!(
                "{}/permissions/{}",
                self.api_item(item_id),
                urlencoding::encode(permission_id)
            ))
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Failed to read the share link: {}",
                response.status()
            )));
        }
        let permission: Permission = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Failed to parse response: {}", e)))?;
        Ok((permission.has_password, permission.expiration))
    }

    /// Remove permission `permission_id` of the item.
    async fn remove_link_permission(
        &self,
        item_id: &str,
        permission_id: &str,
    ) -> Result<(), ProviderError> {
        // An id can be base64 (`+`, `/`, `=`): one path segment, encoded.
        let response = self
            .client
            .delete(format!(
                "{}/permissions/{}",
                self.api_item(item_id),
                urlencoding::encode(permission_id)
            ))
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Failed to remove the share link: {}",
                response.status()
            )));
        }
        Ok(())
    }

    fn api_item(&self, item_id: &str) -> String {
        if item_id == "root" {
            format!("{}/me/drive/root", self.graph_api())
        } else if let Some((drive, item)) = item_id.split_once('/') {
            format!("{}/drives/{}/items/{}", self.graph_api(), drive, item)
        } else {
            format!("{}/me/drive/items/{}", self.graph_api(), item_id)
        }
    }

    /// Convert DriveItem to RemoteEntry
    fn to_remote_entry(&self, item: &DriveItem, parent_path: &str) -> RemoteEntry {
        // A shortcut to a folder arrives here already adopted, with its
        // target's folder facet, so it lists as a folder.
        let is_dir = item.folder.is_some();
        let path = if parent_path == "/" {
            format!("/{}", item.name)
        } else {
            format!("{}/{}", parent_path.trim_end_matches('/'), item.name)
        };

        let mut metadata = HashMap::new();
        metadata.insert("id".to_string(), item.id.clone());
        if let Some(ref url) = item.download_url {
            metadata.insert("downloadUrl".to_string(), url.clone());
        }
        // Server-computed digests from file.hashes (no content download).
        // quickXorHash is proprietary: its own key, never aliased to sha.
        if let Some(h) = item.file.as_ref().and_then(|f| f.hashes.as_ref()) {
            if let Some(ref v) = h.sha1_hash {
                metadata.insert("sha1".to_string(), v.to_ascii_lowercase());
            }
            if let Some(ref v) = h.sha256_hash {
                metadata.insert("sha256".to_string(), v.to_ascii_lowercase());
            }
            if let Some(ref v) = h.quick_xor_hash {
                metadata.insert("quickxor".to_string(), v.clone());
            }
        }

        RemoteEntry {
            name: item.name.clone(),
            path,
            is_dir,
            size: item.size,
            modified: item
                .file_system_info
                .as_ref()
                .and_then(|info| info.last_modified_date_time.clone())
                .or_else(|| item.last_modified_date_time.clone()),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: item.file.as_ref().and_then(|f| f.mime_type.clone()),
            metadata,
        }
    }

    /// Get item by path
    async fn get_item(&self, path: &str) -> Result<DriveItem, ProviderError> {
        // Such a name cannot exist on OneDrive, and Graph answers it with a 400:
        // to a caller it is a path that is not there.
        if path
            .split('/')
            .any(|name| name.contains(RESERVED_NAME_CHARS))
        {
            return Err(ProviderError::NotFound(path.to_string()));
        }
        self.confirm_cached_shortcuts(path).await?;
        match self.fetch_item(path).await {
            // Graph does not follow a path through a shortcut: find the
            // shortcuts among its parents, then address it through them. A
            // lookup that failed for another reason (a 429, a 503) is that
            // error, not the NotFound it was looking behind.
            Err(ProviderError::NotFound(missing)) => {
                if self.discover_remote_parents(path).await? {
                    self.fetch_item(path).await
                } else {
                    Err(ProviderError::NotFound(missing))
                }
            }
            other => other,
        }
    }

    /// Look up each parent of `path` not yet known to be a shortcut or a
    /// plain folder, so a shortcut among them is recorded. `Ok(true)` when
    /// one was. Each folder is looked up once per session: a missing file
    /// under known folders costs no request more. A parent that does not
    /// exist ends the walk (there is nothing below it to address); any other
    /// failure of a lookup is returned, so a throttled or failing server is
    /// never read as "no shortcut here".
    async fn discover_remote_parents(&self, path: &str) -> Result<bool, ProviderError> {
        let clean = path.trim_matches('/');
        let segments: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
        let roots = || self.remote_roots.read().map(|r| r.len()).unwrap_or(0);
        let before = roots();
        for depth in 1..segments.len() {
            let parent = segments[..depth].join("/");
            let known = self
                .remote_root_of(&parent)
                .is_some_and(|(root, _, _)| root == parent)
                || self
                    .plain_folders
                    .read()
                    .is_ok_and(|plain| plain.contains(&shortcut_key(&parent)));
            if known {
                continue;
            }
            let found = roots();
            match self.fetch_item(&parent).await {
                Ok(_) => {}
                Err(ProviderError::NotFound(_)) => break,
                Err(e) => return Err(e),
            }
            if roots() == found {
                self.plain_folders
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(shortcut_key(&parent));
            }
        }
        Ok(roots() > before)
    }

    /// Learn the shortcuts on the way to `path` before an address is built
    /// from it with no lookup of its own (a content GET or PUT, an upload
    /// session, a move's destination): Graph does not follow a path through
    /// a shortcut, so on a fresh session `/Shared/x.bin` would name a file in
    /// this drive. Each parent not yet known is looked up once per session;
    /// known ones cost nothing.
    async fn learn_parents(&self, path: &str) -> Result<(), ProviderError> {
        self.confirm_cached_shortcuts(path).await?;
        self.discover_remote_parents(path).await.map(|_| ())
    }

    /// Read again each cached shortcut `path` lies under, outermost first:
    /// another client may have removed one, or made a plain folder under
    /// its name, since it was learned, and an address built through it
    /// would name a file in the drive it pointed to. A shortcut still there
    /// is recorded afresh by the lookup; one gone is forgotten, so the path
    /// is addressed in this drive. One request per shortcut.
    async fn confirm_cached_shortcuts(&self, path: &str) -> Result<(), ProviderError> {
        let clean = path.trim_matches('/');
        let key = shortcut_key(clean);
        // (cached key, the same folder in the caller's spelling)
        let mut above: Vec<(String, String)> = self
            .remote_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|root| {
                key.strip_prefix(shortcut_key(root).as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
            .map(|root| (root.clone(), same_depth_prefix(clean, &shortcut_key(root))))
            .collect();
        above.sort_by_key(|(root, _)| root.len());
        for (root, spelled) in above {
            let learned = self
                .remote_roots
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&root);
            match self.fetch_item(&spelled).await {
                Ok(_) | Err(ProviderError::NotFound(_)) => {}
                Err(e) => {
                    if let Some(learned) = learned {
                        self.remote_roots
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(root, learned);
                    }
                    return Err(e);
                }
            }
            // Pointed elsewhere now, or gone: the folders learned plain
            // below it were folders of the target it had, and a shortcut
            // nested under one of them would be read as plain.
            let confirmed = self
                .remote_roots
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&shortcut_key(&root))
                .cloned();
            if confirmed != learned {
                let below = format!("{}/", shortcut_key(&root));
                self.plain_folders
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|folder| !folder.starts_with(&below));
            }
        }
        Ok(())
    }

    /// `path` as this session addresses it: a relative path is taken from
    /// the current folder, an absolute one as given.
    fn absolute_path(&self, path: &str) -> String {
        if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        }
    }

    /// One `GET` of the item at `path`, taken into this provider's
    /// addressing (see [`Self::adopt_item`]).
    async fn fetch_item(&self, path: &str) -> Result<DriveItem, ProviderError> {
        let url = self.api_path(path);
        let drive = self
            .remote_root_above(path.trim_matches('/'))
            .map(|(_, drive, _)| drive);

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if response.status().as_u16() == 404 {
            return Err(ProviderError::NotFound(path.to_string()));
        }

        if !response.status().is_success() {
            return Err(onedrive_error_from_response(response, "API error").await);
        }

        let mut item: DriveItem = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;
        let shortcut = item.remote_item.is_some();
        // The live item decides what the path is now: a shortcut cached here
        // and replaced since by a plain item is forgotten, so nothing created
        // or listed inside the path goes to the drive it pointed to. A
        // shortcut still there is recorded afresh by adopt_item.
        let key = shortcut_key(path);
        if shortcut {
            self.plain_folders
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
        } else {
            self.remote_roots
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|root, _| shortcut_key(root) != key);
        }
        self.adopt_item(&mut item, Some(path), drive.as_deref());
        // A folder read here is known not to be a shortcut: the next address
        // under it needs no lookup to tell.
        if !shortcut && item.folder.is_some() {
            self.plain_folders
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(shortcut_key(path));
        }
        Ok(item)
    }

    /// Get item by ID
    async fn get_item_by_id(&self, item_id: &str) -> Result<DriveItem, ProviderError> {
        let url = self.api_item(item_id);

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProviderError::NotFound(item_id.to_string()));
        }
        if !response.status().is_success() {
            return Err(onedrive_error_from_response(response, "Item lookup failed").await);
        }

        let mut item: DriveItem = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;
        let drive = item_id.split_once('/').map(|(drive, _)| drive);
        self.adopt_item(&mut item, None, drive);
        Ok(item)
    }

    /// List children with pagination
    /// The children of folder `item_id`, which lives at `parent_path`.
    async fn list_children(
        &self,
        item_id: &str,
        parent_path: &str,
    ) -> Result<Vec<DriveItem>, ProviderError> {
        let mut all_items = Vec::new();
        // KE-B3.2: honor `--onedrive-list-chunk` by appending `$top=N` on the
        // first request. Continuation links returned by Graph already encode
        // the page size, so subsequent requests follow the server-issued URL
        // verbatim and the chunk parameter is sticky for the rest of the
        // sweep.
        let mut url = match self.effective_list_chunk() {
            Some(n) => format!("{}/children?$top={}", self.api_item(item_id), n),
            None => format!("{}/children", self.api_item(item_id)),
        };

        loop {
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !response.status().is_success() {
                return Err(onedrive_error_from_response(response, "List error").await);
            }

            let result: ChildrenResponse = response
                .json()
                .await
                .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

            let drive = item_id.split_once('/').map(|(drive, _)| drive);
            all_items.extend(result.value.into_iter().map(|mut child| {
                let path = format!("{}/{}", parent_path.trim_end_matches('/'), child.name);
                self.adopt_item(&mut child, Some(&path), drive);
                child
            }));

            match result.next_link {
                Some(next) => {
                    url = super::next_page_on_api_origin(
                        &self.graph_api(),
                        &next,
                        "OneDrive listing",
                    )?
                }
                None => break,
            }
        }

        Ok(all_items)
    }

    /// Whether `item` is a shortcut whose target cannot be listed: a Personal
    /// Vault arrives as a folder shortcut that reads as empty and answers its
    /// children with `400 ObjectHandle is Invalid`. Nothing else tells it from
    /// a shortcut, and its name changes with the account's language. It is
    /// reported like a link, which a compare or a sync leaves alone on both
    /// sides, so one folder cannot fail a whole tree and a mirror cannot read it
    /// as deleted. Only a shortcut that does not report children is asked.
    async fn is_unreachable_shortcut(&self, item: &DriveItem, path: &str) -> bool {
        if item
            .folder
            .as_ref()
            .and_then(|f| f.child_count)
            .unwrap_or(0)
            != 0
        {
            return false;
        }
        let target = self
            .remote_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(root, _)| shortcut_key(root) == shortcut_key(path))
            .map(|(_, (drive, id))| format!("{drive}/{id}"));
        let Some(target) = target else {
            return false;
        };
        // Any other failure says nothing about the folder: it stays a folder, and
        // a walk that lists it fails as it would have.
        let Ok(header) = self.auth_header().await else {
            return false;
        };
        let Ok(response) = self
            .client
            .get(format!("{}/children?$top=1", self.api_item(&target)))
            .header(AUTHORIZATION, header)
            .send()
            .await
        else {
            return false;
        };
        if response.status() != reqwest::StatusCode::BAD_REQUEST {
            return false;
        }
        object_handle_is_invalid(&response.text().await.unwrap_or_default())
    }

    /// List items in the recycle bin
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let mut all_entries = Vec::new();
        let mut url = format!("{}/me/drive/special/deleted/children", self.graph_api());

        loop {
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !response.status().is_success() {
                let status = response.status();
                if status == reqwest::StatusCode::BAD_REQUEST {
                    // The one 400 this endpoint produces on a healthy token is
                    // Graph saying the recycle bin is not addressable for this
                    // account (#397). Say that, instead of the raw JSON.
                    let text = response.text().await.unwrap_or_default();
                    if let Some(limit) =
                        recycle_bin_not_exposed(status, &text, self.drive_type.as_deref())
                    {
                        return Err(limit);
                    }
                    return Err(ProviderError::Other(format!(
                        "List trash failed: {}: {}",
                        status,
                        sanitize_api_error(&text)
                    )));
                }
                return Err(onedrive_error_from_response(response, "List trash failed:").await);
            }

            let result: ChildrenResponse = response
                .json()
                .await
                .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

            for item in &result.value {
                all_entries.push(self.to_remote_entry(item, "/Trash"));
            }

            match result.next_link {
                Some(next) => {
                    url = super::next_page_on_api_origin(
                        &self.graph_api(),
                        &next,
                        "OneDrive trash listing",
                    )?
                }
                None => break,
            }
        }

        info!("Listed {} trashed items", all_entries.len());
        Ok(all_entries)
    }

    /// KE-B3.1: the sweep after an upload with `--onedrive-no-versions`:
    /// resolve `path` afresh and delete the item's older versions. `stage`
    /// names the upload path in the warning when the resolve fails.
    /// The sweep of `--onedrive-no-versions`, on the item the upload wrote
    /// (its id from Graph's answer). Resolved again by path, a file that
    /// took the path between the upload and the sweep would lose its own
    /// history; an answer without an id skips the sweep.
    async fn purge_versions_after_upload(
        &mut self,
        item_id: Option<&str>,
        path: &str,
        stage: &str,
    ) {
        match item_id {
            Some(item_id) => self.purge_old_versions(item_id).await,
            None => warn!(
                "onedrive --onedrive-no-versions: the {} answer for {} named no item; sweep skipped",
                stage, path
            ),
        }
    }

    /// Restore an item from the recycle bin
    pub async fn restore_from_trash(&mut self, item_id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/me/drive/items/{}/restore", self.graph_api(), item_id);

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() && response.status().as_u16() != 204 {
            return Err(onedrive_error_from_response(response, "Restore failed:").await);
        }

        info!("Restored from trash: {}", item_id);
        Ok(())
    }

    /// Look up the items in the recycle bin of the exact name `basename`
    /// that were deleted from the folder `parent_id`. Pages through up to
    /// `MAX_PAGES` of results and returns the id of every match. By name
    /// alone the first match from any folder was taken, so a purge of
    /// `/new/a.txt` hard-deleted a trashed `/old/a.txt`. An item whose
    /// `parentReference` names no folder is not a match: nothing can tell it
    /// to be this path.
    ///
    /// Microsoft Graph does NOT expose a documented endpoint for the OneDrive
    /// Personal recycle bin: `/me/drive/special/deleted/children` is the
    /// shape used by `list_trash` but most personal tenants reject it with
    /// `invalidRequest: The special folder identifier isn't valid`. When
    /// that happens we fall back to no match so `delete_permanent`
    /// becomes a no-op rather than a hard failure: the benchmark wiring
    /// already accepts that and surfaces it as `trash_purged: false`. Tenants
    /// where the endpoint does work (some Business accounts) keep the search
    /// behaviour. Microsoft auto-purges OneDrive recycle bins after 30 days.
    async fn find_trashed_in(
        &mut self,
        basename: &str,
        parent_id: &str,
    ) -> Result<Vec<String>, ProviderError> {
        // Every page is read before the caller decides that the path has one
        // match: a second item of the name on a page never read would make
        // the first look like the only one, and it would be purged. A bin
        // that does not end within `MAX_PAGES` is refused, not read as
        // complete.
        const MAX_PAGES: usize = 25;
        let mut url = format!(
            "{}/me/drive/special/deleted/children?$top=200",
            self.graph_api()
        );
        let mut pages = 0;
        let mut matches = Vec::new();
        loop {
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                // Graph's own word that this account's recycle bin is not
                // addressable (#397) is the limit, said as one: as "no
                // match" it read as "no trash", and a purged folder stayed
                // in the bin without a word (#368).
                if let Some(limit) =
                    recycle_bin_not_exposed(status, &text, self.drive_type.as_deref())
                {
                    return Err(limit);
                }
                // Any other 400 / 404 on the recycle bin endpoint: no match,
                // so the caller does not abort with a misleading error.
                if status.as_u16() == 400 || status.as_u16() == 404 {
                    return Ok(Vec::new());
                }
                return Err(ProviderError::Other(format!(
                    "Recycle bin search failed: {}",
                    sanitize_api_error(&text)
                )));
            }
            let result: ChildrenResponse = response.json().await.map_http_err(|e| {
                ProviderError::Other(format!("Recycle bin parse error: {}", e))
            })?;
            matches.extend(result.value.into_iter().filter_map(|item| {
                let from = item.parent_reference.as_ref()?.id.as_deref()?;
                (item.name == basename && from == parent_id).then_some(item.id)
            }));
            pages += 1;
            match result.next_link {
                Some(next) if pages < MAX_PAGES => {
                    url = super::next_page_on_api_origin(
                        &self.graph_api(),
                        &next,
                        "OneDrive recycle bin listing",
                    )?
                }
                Some(_) => {
                    return Err(ProviderError::ServerError(format!(
                        "Not purged: the recycle bin did not end within {MAX_PAGES} pages, so a second {basename} cannot be ruled out"
                    )))
                }
                None => return Ok(matches),
            }
        }
    }

    /// Permanently delete an item by ID
    ///
    /// OneDrive's DELETE on a trashed item permanently removes it.
    pub async fn permanent_delete(&mut self, item_id: &str) -> Result<(), ProviderError> {
        let url = self.api_item(item_id);

        let response = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        // 204 No Content is success, 404 means already gone
        if !response.status().is_success() && response.status().as_u16() != 404 {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Permanent delete failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Permanently deleted item: {}", item_id);
        Ok(())
    }

    /// Resolve path to item ID
    /// The item id `path` names on the server now: one lookup by path. No
    /// id is cached: a cached id still names an item another client moved
    /// away from the path, and confirming it would cost the same one request
    /// as this lookup.
    async fn live_item_id(&mut self, path: &str) -> Result<String, ProviderError> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok("root".to_string());
        }
        Ok(self.get_item(path).await?.id)
    }

    /// The id to address what is INSIDE the folder at `path`: for a shortcut
    /// or a shared folder its target in the other drive, for anything else
    /// the item itself. Listing, creating and copying or moving into a
    /// folder use this; operations on the item itself use [`Self::resolve_path`].
    async fn resolve_container(&mut self, path: &str) -> Result<String, ProviderError> {
        let id = self.live_item_id(path).await?;
        let clean = path.trim_matches('/');
        Ok(match self.remote_root_of(clean) {
            Some((root, drive, target)) if root == clean => format!("{drive}/{target}"),
            _ => id,
        })
    }

    /// Rename or move with one PATCH of the item. `conflict` is Graph's
    /// `@microsoft.graph.conflictBehavior`: none for a rename, which Graph
    /// then refuses onto a taken name (409 `nameAlreadyExists`, reported as
    /// AlreadyExists), and `replace` for a replace, which Graph performs in
    /// the same request.
    async fn patch_into_place(
        &mut self,
        from: &str,
        to: &str,
        conflict: Option<&str>,
    ) -> Result<(), ProviderError> {
        let from_path = if from.starts_with('/') {
            from.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), from)
        };

        let to_path = if to.starts_with('/') {
            to.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), to)
        };
        // Onto itself there is nothing to move, and a replace must not name
        // the item as its own conflict.
        if from_path.trim_end_matches('/') == to_path.trim_end_matches('/') {
            return Ok(());
        }

        let item_id = self.live_item_id(&from_path).await?;
        let new_name = to_path.rsplit('/').next().unwrap_or(&to_path);

        // Determine source and destination parent paths
        let from_parent = parent_of_absolute(&from_path);
        let to_parent = parent_of_absolute(&to_path);

        let is_move = from_parent != to_parent;

        let body = if is_move {
            let to_parent_clean = to_parent.trim_matches('/');
            // The destination folder may be, or lie under, a shortcut this
            // session has not met yet.
            self.learn_parents(&to_path).await?;
            let parent_reference = if self.remote_root_of(to_parent_clean).is_some() {
                // Under a shortcut the path form names the wrong drive.
                Self::parent_reference_of(&self.resolve_container(&to_parent).await?)
            } else if to_parent_clean.is_empty() {
                serde_json::json!({ "path": "/drive/root:" })
            } else {
                serde_json::json!({ "path": format!("/drive/root:/{}", to_parent_clean) })
            };
            serde_json::json!({
                "name": new_name,
                "parentReference": parent_reference
            })
        } else {
            serde_json::json!({
                "name": new_name
            })
        };

        let mut url = self.api_item(&item_id);
        if let Some(behavior) = conflict {
            url.push_str(&format!(
                "?{}={behavior}",
                urlencoding::encode("@microsoft.graph.conflictBehavior")
            ));
        }

        let response = self
            .client
            .patch(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            // Only Graph's own code for a taken name: Graph answers 409 for
            // other conflicts too, a missing parent among them.
            if text.contains("nameAlreadyExists") {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            return Err(ProviderError::Other(format!(
                "Rename/move failed ({status}): {}",
                sanitize_api_error(&text)
            )));
        }

        // The ids cached for either path and everything under them now point
        // at a moved item, or at the one a replace sent to the recycle bin.
        self.forget_subtree(from_path.trim_matches('/'));
        self.forget_subtree(to_path.trim_matches('/'));

        info!("Renamed {} to {}", from, to);
        Ok(())
    }

    /// Give an uploaded file its local date. The upload has already succeeded,
    /// so a refusal costs only the date: the Compare reads the file as newer
    /// here, and the sync index still recognises it.
    async fn keep_local_date(&self, path: &str, date: &str) {
        let body = serde_json::json!({"fileSystemInfo": {"lastModifiedDateTime": date}});
        let request = match self.auth_header().await {
            Ok(auth) => self
                .client
                .patch(self.api_path(path))
                .header(AUTHORIZATION, auth)
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            Err(error) => {
                tracing::warn!("OneDrive: could not keep the date of {path}: {error}");
                return;
            }
        };
        let answer = request
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()));
        match answer {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                tracing::warn!(
                    "OneDrive: could not keep the date of {path}: HTTP {}",
                    response.status()
                );
            }
            Err(error) => tracing::warn!("OneDrive: could not keep the date of {path}: {error}"),
        }
    }

    /// Resolve `remote_path` against the current directory and POST
    /// `<its address>:/createUploadSession`, returning the per-session
    /// `uploadUrl`. Used by the multipart trait; `resume_upload` opens its
    /// session the same way, so both agree on the item a session targets.
    async fn open_upload_session(&mut self, remote_path: &str) -> Result<String, ProviderError> {
        let path = self.absolute_path(remote_path);
        self.learn_parents(&path).await?;
        let url = format!("{}:/createUploadSession", self.api_path(&path));

        let body = serde_json::json!({
            "item": {
                "@microsoft.graph.conflictBehavior": "replace"
            }
        });

        let auth = self.auth_header().await?;
        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(
                onedrive_error_from_response(response, "Create upload session failed:").await,
            );
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct UploadSession {
            upload_url: String,
        }
        let session: UploadSession = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;
        Ok(session.upload_url)
    }
}

impl OneDriveProvider {
    fn apply_drive_response(&mut self, body: &serde_json::Value) {
        if let Some(email) = body["owner"]["user"]["email"].as_str() {
            self.account_email = Some(email.to_string());
        }
        self.account_id = body["owner"]["user"]["id"].as_str().map(str::to_string);
        self.drive_id = body["id"].as_str().map(str::to_string);
        self.drive_type = body["driveType"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    fn resume_account(&self) -> Option<String> {
        self.sync_namespace_identity()
            .or_else(|| self.account_email.clone())
    }

    fn resume_account_for_drive(&self, drive_id: Option<&str>) -> Option<String> {
        drive_id
            .filter(|drive_id| !drive_id.is_empty())
            .map(str::to_string)
            .or_else(|| self.resume_account())
    }
}

#[async_trait]
impl StorageProvider for OneDriveProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        self.oauth_manager
            .sync_owner_identity(&self.oauth_config())
            .map(Some)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::OneDrive
    }

    fn display_name(&self) -> String {
        "OneDrive".to_string()
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self
            .account_id
            .as_deref()
            .filter(|account_id| !account_id.trim().is_empty())?;
        let drive_id = self
            .drive_id
            .as_deref()
            .filter(|drive_id| !drive_id.trim().is_empty())?;
        self.connected
            .then(|| serde_json::json!(["onedrive", account_id, drive_id]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.drive_id = None;
        self.account_email = None;
        if !self.is_authenticated() {
            return Err(ProviderError::AuthenticationFailed(
                "Not authenticated. Call start_auth() first.".to_string(),
            ));
        }

        // Validate by getting drive info
        let url = format!("{}/me/drive", self.graph_api());

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(ProviderError::AuthenticationFailed(
                "Invalid token".to_string(),
            ));
        }

        // Parse owner and drive identity from drive info
        if let Ok(body) = response.json::<serde_json::Value>().await {
            self.apply_drive_response(&body);
            // #128-D: persist the Graph drive id + driveType so an rclone export
            // can emit a usable remote. rclone's `onedrive` backend needs
            // `drive_id` + `drive_type` (it fails at use with "unable to get
            // drive_id and drive_type"); AeroFTP operates on the `/me/drive`
            // shortcut and never stored them. The `/me/drive` response carries
            // both, so capture them into the vault under per-profile keys the
            // bridge export injects into `options.drive_id`/`drive_type`.
            if !self.profile_id.is_empty() {
                if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
                    if let Some(drive_id) =
                        body["id"].as_str().map(str::trim).filter(|s| !s.is_empty())
                    {
                        keep_drive_hint(&store, "onedrive_drive_id", &self.profile_id, drive_id);
                    }
                    if let Some(drive_type) = body["driveType"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        keep_drive_hint(
                            &store,
                            "onedrive_drive_type",
                            &self.profile_id,
                            drive_type,
                        );
                    }
                }
            }
        }

        self.connected = true;
        self.current_path = "/".to_string();
        self.current_item_id = "root".to_string();

        info!("Connected to OneDrive");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.remote_roots
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.plain_folders
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.account_id = None;
        self.drive_id = None;
        self.account_email = None;
        info!("Disconnected from OneDrive");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let (item_id, parent_path) = if path == "." || path.is_empty() {
            (self.current_item_id.clone(), self.current_path.clone())
        } else if path.starts_with('/') {
            let id = self.resolve_container(path).await?;
            (id, path.to_string())
        } else {
            let full_path = format!("{}/{}", self.current_path.trim_end_matches('/'), path);
            let id = self.resolve_container(&full_path).await?;
            (id, full_path)
        };

        use futures_util::StreamExt;
        let items = self.list_children(&item_id, &parent_path).await?;
        let this = &*self;
        let parent = parent_path.as_str();
        // Built first: a closure in the stream cannot be sent across this await.
        let probes: Vec<_> = items
            .iter()
            .map(|item| async move {
                let mut entry = this.to_remote_entry(item, parent);
                entry.is_symlink = tokio::time::timeout(
                    SHORTCUT_PROBE_TIMEOUT,
                    this.is_unreachable_shortcut(item, &entry.path),
                )
                .await
                .unwrap_or(false);
                entry
            })
            .collect();
        Ok(futures_util::stream::iter(probes)
            .buffered(SHORTCUT_PROBES)
            .collect()
            .await)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let new_path = if path.starts_with('/') {
            path.to_string()
        } else if path == ".." {
            let mut parts: Vec<&str> = self
                .current_path
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            parts.pop();
            if parts.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", parts.join("/"))
            }
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };

        let item_id = self.resolve_container(&new_path).await?;

        // Verify it's a folder
        let item = self.get_item_by_id(&item_id).await?;
        if item.folder.is_none() {
            return Err(ProviderError::InvalidPath(format!(
                "{} is not a folder",
                path
            )));
        }

        self.current_item_id = item_id;
        self.current_path = if new_path == "/" {
            "/".to_string()
        } else {
            new_path
        };

        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.cd("..").await
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let path = self.absolute_path(remote_path);

        let item = self.get_item(&path).await?;

        // Get download URL
        let download_url = if let Some(url) = item.download_url {
            url
        } else {
            // Request content
            let url = format!("{}:/content", self.api_path(&path));

            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            // Follow redirect to get actual download URL
            if response.status().is_redirection() {
                response
                    .headers()
                    .get("Location")
                    .and_then(|h| h.to_str().ok())
                    .map(String::from)
                    .ok_or_else(|| ProviderError::Other("No download URL".to_string()))?
            } else {
                return Err(ProviderError::Other("Cannot get download URL".to_string()));
            }
        };

        // Download content with streaming
        use futures_util::StreamExt;

        let response = self
            .client
            .get(&download_url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(onedrive_error_from_response(response, "Download failed").await);
        }

        let mut stream = response.bytes_stream();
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

        info!("Downloaded {} to {}", remote_path, local_path);
        Ok(())
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let path = self.absolute_path(remote_path);

        let item = self.get_item(&path).await?;

        // Get download URL (same logic as download())
        let account = self.resume_account_for_drive(
            item.parent_reference
                .as_ref()
                .and_then(|parent| parent.drive_id.as_deref()),
        );
        let source = super::atomic_write::ResumeSource::new(
            "onedrive",
            &self.graph_api(),
            &super::atomic_write::ResumeSource::account(&self.profile_id, account.as_deref()),
            &item.id,
        );
        let download_url = if let Some(url) = item.download_url {
            url
        } else {
            let url = format!("{}:/content", self.api_path(&path));
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if response.status().is_redirection() {
                response
                    .headers()
                    .get("Location")
                    .and_then(|h| h.to_str().ok())
                    .map(String::from)
                    .ok_or_else(|| ProviderError::Other("No download URL".to_string()))?
            } else {
                return Err(ProviderError::Other("Cannot get download URL".to_string()));
            }
        };

        // OneDrive pre-authenticated download URLs don't need auth headers
        super::http_resumable_download(
            local_path,
            &source,
            |range_header| {
                let mut req = self.client.get(&download_url);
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
        let path = self.absolute_path(remote_path);

        self.learn_parents(&path).await?;
        let url = format!("{}:/content", self.api_path(&path));

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        // The status first: Graph answers a missing file with 404 and an
        // error JSON, which was returned as the file's content.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProviderError::NotFound(path));
        }
        if !response.status().is_success() {
            return Err(onedrive_error_from_response(response, "Download failed").await);
        }

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(response, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let file_size = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Metadata error: {}", e)))?
            .len();

        // OneDrive simple PUT limit is 4MB; use resumable session for larger files
        const SIMPLE_UPLOAD_LIMIT: u64 = 4 * 1024 * 1024;
        if file_size > SIMPLE_UPLOAD_LIMIT {
            return self
                .resume_upload(local_path, remote_path, 0, on_progress)
                .await;
        }
        // Read before the bytes: a rewrite during the upload must not put the
        // new file's date on them.
        let local_date = super::local_modified_rfc3339(local_path);

        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Open error: {}", e)))?;
        let stream = tokio_util::io::ReaderStream::new(file);
        let body = reqwest::Body::wrap_stream(crate::transfer_dag::throttle::throttle_stream(
            stream,
            crate::transfer_dag::governor::TransferDirection::Upload,
        ));

        let path = self.absolute_path(remote_path);

        self.learn_parents(&path).await?;
        let url = format!("{}:/content", self.api_path(&path));

        let response = self
            .client
            .put(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Content-Length", file_size.to_string())
            .body(body)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(onedrive_error_from_response(response, "Upload failed:").await);
        }
        // The item the upload wrote, named by Graph's answer: the sweep goes
        // to its versions, never to whatever the path names by then.
        let uploaded = uploaded_item_id(response).await;

        info!("Uploaded {} to {}", local_path, remote_path);

        // KE-B3.1: post-upload version sweep. Resolve path → item_id and
        // delete all non-current versions. Failures are logged but the
        // upload is still reported as success.
        // Before the sweep: setting the date can add a version.
        if let Some(date) = local_date {
            self.keep_local_date(&path, &date).await;
        }
        if self.no_versions {
            self.purge_versions_after_upload(uploaded.as_deref(), &path, "post-upload")
                .await;
        }

        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // OneDrive (Graph API) rejects item names containing '/'. We must split
        // the path so `folder_name` is a single component and `parent_path`
        // points at an existing directory. This applies to both absolute paths
        // ("/a/b/c") and relative paths ("a/b/c"): in both cases we keep only
        // the leaf as the new folder name.
        let (parent_path, folder_name) = if path.starts_with('/') {
            let p = path.trim_matches('/');
            if let Some(pos) = p.rfind('/') {
                (format!("/{}", &p[..pos]), &p[pos + 1..])
            } else {
                ("/".to_string(), p)
            }
        } else if let Some(pos) = path.rfind('/') {
            // Relative path with embedded '/': split into parent + leaf and
            // anchor the parent against current_path. Without this branch,
            // mkdir("aeroftp-bench/<uuid>") would have been forwarded to the
            // OneDrive API as a single name with '/', which the API rejects
            // with "The item name cannot contain a '/'".
            let base = self.current_path.trim_end_matches('/');
            let parent = if base.is_empty() || base == "/" {
                format!("/{}", &path[..pos])
            } else {
                format!("{}/{}", base, &path[..pos])
            };
            (parent, &path[pos + 1..])
        } else {
            (self.current_path.clone(), path)
        };

        let parent_id = self.resolve_container(&parent_path).await?;

        let body = serde_json::json!({
            "name": folder_name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail"
        });

        let url = format!("{}/children", self.api_item(&parent_id));

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            // Same mapping as rename: only Graph's own code for a taken name is
            // AlreadyExists (a 409 can also mean a missing parent), so callers
            // that create a folder idempotently can tell "already there" apart.
            if text.contains("nameAlreadyExists") {
                return Err(ProviderError::AlreadyExists(path.to_string()));
            }
            return Err(ProviderError::Other(format!(
                "mkdir failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Created folder: {}", path);
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let full_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };

        // A 404 says the id is gone, not the path. Another client may have
        // trashed the item and made a new one under the same path between
        // the lookup and the DELETE: read as done, that 404 left the live
        // item in place and logged "Deleted". The path is resolved again
        // once, and only a lookup that finds nothing there, or a second 404,
        // makes this NotFound.
        let mut item_id = self.live_item_id(&full_path).await?;
        let mut resolved_again = false;
        loop {
            let url = self.api_item(&item_id);
            let sent = self
                .client
                .delete(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await;
            // Whatever the answer, the ids cached for the item and everything
            // under it, under any capitalization, point into the recycle bin
            // or at nothing.
            self.forget_subtree(full_path.trim_matches('/'));
            let response = sent.map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
            let status = response.status();
            if status.as_u16() == 404 {
                if resolved_again {
                    return Err(ProviderError::NotFound(path.to_string()));
                }
                resolved_again = true;
                item_id = self.live_item_id(&full_path).await?;
                continue;
            }
            if !status.is_success() {
                return Err(ProviderError::Other(format!("Delete failed: {}", status)));
            }
            break;
        }

        info!("Deleted: {}", path);
        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: Graph's DELETE sends a folder to the
        // recycle bin with everything in it. The folder is read first
        // (`folder.childCount`, its cTag and eTag): one that holds anything
        // is refused, and the DELETE carries `If-Match` with the tag read
        // ([`rmdir_condition`]). The cTag changes with the folder's content,
        // so a child added in between is refused with 412 instead of taken.
        // OneDrive for Business returns no cTag on folders: there the eTag is
        // the condition, which a new child may leave unchanged, so the
        // `childCount` read is the check and one round trip is the window, as
        // on the backends that check with a listing.
        let full_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };
        let item_id = self.live_item_id(&full_path).await?;
        let url = format!("{}?$select=id,eTag,cTag,folder", self.api_item(&item_id));
        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if response.status().as_u16() == 404 {
            return Err(ProviderError::NotFound(path.to_string()));
        }
        if !response.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Reading the folder failed: {}",
                response.status()
            )));
        }
        let item: serde_json::Value = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        let Some(folder) = item.get("folder") else {
            return Err(ProviderError::InvalidPath(format!(
                "{path} is not a folder"
            )));
        };
        match folder.get("childCount").and_then(|c| c.as_u64()) {
            Some(0) => {}
            Some(count) => return Err(super::directory_not_empty(path, count as usize)),
            // A folder facet without a count: the listing decides.
            None => self.refuse_non_empty_dir(path).await?,
        }
        // The DELETE is sent only on the condition of the eTag read: without
        // one, Graph would take a child added after the read along with the
        // folder (CodeRabbit on #979).
        let Some(etag) = rmdir_condition(&item) else {
            return Err(ProviderError::Other(format!(
                "{path} was not removed: Graph gave no eTag to delete it on condition"
            )));
        };
        let response = self
            .client
            .delete(self.api_item(&item_id))
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(reqwest::header::IF_MATCH, etag)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        match response.status().as_u16() {
            412 => {
                return Err(ProviderError::DirectoryNotEmpty(format!(
                    "{path} changed between the check and the delete; it stays"
                )))
            }
            404 => {}
            status if !response.status().is_success() => {
                return Err(ProviderError::Other(format!("Delete failed: {status}")))
            }
            _ => {}
        }
        self.forget_subtree(full_path.trim_matches('/'));
        info!("Removed empty folder: {}", path);
        Ok(())
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // OneDrive delete removes folders with contents
        self.delete(path).await
    }

    /// The recycle-bin item of the exact name trashed from the path's
    /// folder, purged by id. The folder is looked up by Graph, not by the
    /// cache (a folder made again under the same path has another id), and
    /// when it is no longer there nothing in the recycle bin can be told to
    /// be this path: Ok(false). Several items of the name trashed from it are
    /// refused, see [`super::the_one_trashed_item`].
    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        let full_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };
        let trimmed = full_path.trim_matches('/');
        let (parent_path, basename) = match trimmed.rfind('/') {
            Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
            None => ("", trimmed),
        };
        if basename.is_empty() {
            return Ok(false);
        }
        let parent_id = match self.get_item(parent_path).await {
            Ok(folder) => folder.id,
            Err(ProviderError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let matches = self.find_trashed_in(basename, &parent_id).await?;
        match super::the_one_trashed_item(path, matches)? {
            Some(id) => {
                self.permanent_delete(&id).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.patch_into_place(from, to, None).await
    }

    /// Graph replaces the item at the destination in the same PATCH that
    /// moves the source there (`conflictBehavior=replace`): an atomic
    /// replace. Never across types: Graph would put a file in place of a
    /// whole folder.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let source = self.stat(from).await?;
        match self.stat(to).await {
            // The source itself, found at `to` by a rename that only changes
            // the letter case: there is no other item to replace, and the
            // PATCH must not name the item as its own conflict.
            Ok(occupant)
                if occupant.metadata.contains_key("id")
                    && occupant.metadata.get("id") == source.metadata.get("id") =>
            {
                return self.patch_into_place(from, to, None).await;
            }
            Ok(occupant) => super::refuse_replace_across_types(to, source.is_dir, occupant.is_dir)?,
            Err(ProviderError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        self.patch_into_place(from, to, Some("replace")).await
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let full_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };

        let item = self.get_item(&full_path).await?;

        let parent = full_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("/");
        Ok(self.to_remote_entry(&item, parent))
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

    fn supports_checksum(&self) -> bool {
        true
    }

    /// Server-computed digests from `file.hashes` (one item GET, no
    /// content download). `quickxor` is Microsoft's proprietary hash,
    /// returned under its own key, never aliased to sha1/sha256.
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut out = HashMap::new();
        for algo in ["sha1", "sha256", "quickxor"] {
            if let Some(v) = entry.metadata.get(algo) {
                out.insert(algo.to_string(), v.clone());
            }
        }
        Ok(out)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok("Microsoft OneDrive (Graph API v1.0)".to_string())
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: true,
            supports_permissions: true,
            available_permissions: vec!["view".into(), "edit".into()],
            ..Default::default()
        }
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        let full_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };

        // Resolve path to item ID
        let item_id = self.live_item_id(&full_path).await?;

        // Create a sharing link using Graph API
        // POST /me/drive/items/{item-id}/createLink
        let url = format!("{}/createLink", self.api_item(&item_id));

        // OneDrive Graph API: type "view"/"edit", password (Personal only), expirationDateTime
        let link_type = match options.permissions.as_deref() {
            Some("edit") => "edit",
            _ => "view",
        };
        // KE-B3.3: override the scope when --onedrive-link-scope was set.
        // Falls back to `anonymous` (the historical hardcoded value) so
        // callers without the knob see no behaviour change.
        let mut body = serde_json::json!({
            "type": link_type,
            "scope": self.effective_link_scope(),
        });
        let deadline = match options.expires_in_secs {
            Some(secs) => Some(super::share_link_deadline(chrono::Utc::now(), secs)?),
            None => None,
        };
        if let Some(deadline) = deadline {
            body["expirationDateTime"] =
                serde_json::Value::String(deadline.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        }
        if let Some(ref pw) = options.password {
            body["password"] = serde_json::json!(pw);
        }
        // `createLink` hands back a link of the same type and scope the item
        // has already: the links it has before are known, so one that comes
        // back without what was asked is removed only if this call made it.
        let restricted = options.password.is_some() || deadline.is_some();
        let before = if restricted {
            Some(self.link_permission_ids(&item_id).await?)
        } else {
            None
        };

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        let status = response.status();

        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            // Graph can repeat the password it refused.
            let sent: Vec<String> = options.password.iter().cloned().collect();
            let shown = match super::json_reply_without_sent_values(&text, &sent) {
                Some(shown) => sanitize_api_error(&shown),
                None => super::reply_with_a_sent_value(text.len()),
            };
            return Err(ProviderError::Other(format!(
                "Failed to create share link: {} - {}",
                status, shown
            )));
        }

        #[derive(Deserialize)]
        struct Link {
            #[serde(rename = "webUrl")]
            web_url: Option<String>,
        }
        #[derive(Deserialize)]
        struct CreateLinkResponse {
            #[serde(default)]
            id: Option<String>,
            link: Link,
            #[serde(default, rename = "hasPassword")]
            has_password: Option<bool>,
            #[serde(default, rename = "expirationDateTime")]
            expiration: Option<String>,
        }

        let result: CreateLinkResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Failed to parse response: {}", e)))?;

        let url = result
            .link
            .web_url
            .ok_or_else(|| ProviderError::Other("No share URL in response".to_string()))?;

        // A permission the item had before is a link Graph gave back: its
        // password, if it has one, is the old one, and Graph shows no
        // password, so the one sent is not confirmed.
        // Graph answers `201 Created` for a link it made and `200 OK` for one
        // the item had: a link another client made after the item's links
        // were read is not in `before`, and still answers 200.
        let reused = status != reqwest::StatusCode::CREATED
            || matches!((&result.id, &before), (Some(id), Some(before)) if before.contains(id));
        // A link handed out is one whose restrictions Graph states. When the
        // answer to a new link leaves one out, the permission is read back;
        // a setting neither states is not taken as applied.
        let (mut has_password, mut expiration) = (result.has_password, result.expiration);
        let unstated = (options.password.is_some() && has_password.is_none())
            || (deadline.is_some() && expiration.is_none());
        if unstated && !reused {
            if let Some(id) = &result.id {
                // Both settings from the one permission read: a password the
                // answer stated is not paired with an expiry only the
                // permission states, and a permission that contradicts the
                // answer is the one taken.
                if let Ok(stated) = self.link_permission_settings(&item_id, id).await {
                    (has_password, expiration) = stated;
                }
            }
        }
        // What Graph states against what was asked: no password, an expiry
        // later than asked (with a minute of slack) or already past.
        let expiry = expiration
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
        let missing = if options.password.is_some() && has_password == Some(false) {
            Some("the password")
        } else if options.password.is_some() && reused {
            Some("a password it is known to carry")
        } else if deadline.is_some() && reused && expiration.is_none() {
            // A link the item had keeps its own expiry, not the one sent:
            // one Graph does not state may be none at all, a link that
            // outlives the deadline asked for.
            Some("an expiry it is known to carry")
        } else if options.password.is_some() && has_password.is_none() {
            Some("a password it states")
        } else if deadline.is_some() && expiration.is_none() {
            Some("an expiry it states")
        } else if deadline.is_some_and(|deadline| {
            expiration.is_some()
                && !expiry.is_some_and(|at| {
                    at <= deadline + chrono::Duration::seconds(60) && at > chrono::Utc::now()
                })
        }) {
            Some("the expiry")
        } else {
            None
        };
        if let Some(missing) = missing {
            let outcome = match (&result.id, reused) {
                (Some(id), false) => match self.remove_link_permission(&item_id, id).await {
                    Ok(()) => "it was removed again",
                    Err(_) => "removing it failed too, so remove it in OneDrive",
                },
                (Some(_), true) => "it is a link the file had already, left in place for its recipients, so check its settings in OneDrive",
                (None, _) => "OneDrive gives no id to tell whether the link is new, so it was left in place; check it in OneDrive",
            };
            return Err(ProviderError::Other(format!(
                "OneDrive gave the share link without {missing}; {outcome}"
            )));
        }

        info!("Created share link for {}", path);
        Ok(ShareLinkResult {
            url,
            password: None,
            // Asked for, an expiry is handed out only as Graph states it.
            expires_at: expiry.map(|at| at.to_rfc3339()),
        })
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real Graph `/copy` implementation lives on
        // `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.server_side_copy_observed(from, to, &super::NoopServerCopyObserver)
            .await
    }

    async fn server_side_copy_observed(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        if let Some(job) = self.start_server_side_copy(from, to, observer).await? {
            job.wait(observer).await?;
        }
        info!("Copied {} to {}", from, to);
        Ok(())
    }

    /// Graph copies asynchronously: the 202 carries a monitor URL, and the
    /// copy is done only when the monitor says so. Returning at the 202 let
    /// a refresh miss the copy and hid a copy the server then failed.
    async fn start_server_side_copy(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<Option<Box<dyn super::ServerCopyJob>>, ProviderError> {
        let from_path = if from.starts_with('/') {
            from.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), from)
        };

        let from_id = self.live_item_id(&from_path).await?;

        // Resolve destination parent and name
        let (to_parent_path, to_name) = copy_destination(&self.current_path, to);

        let to_parent_id = self.resolve_container(&to_parent_path).await?;

        let body = serde_json::json!({
            "parentReference": Self::parent_reference_of(&to_parent_id),
            "name": to_name
        });

        let url = format!("{}/copy", self.api_item(&from_id));

        // Read first: it can refresh the token over the network, and a Stop
        // pressed meanwhile must be seen below.
        let auth = self.auth_header().await?;

        // A Stop raised while the copy waited (a job slot, the provider lock,
        // the lookups above) ends it before Graph is asked: nothing starts.
        super::server_copy_progress::stop_before_write(observer)?;

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        // OneDrive copy returns 202 Accepted (async operation)
        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Copy failed: {}",
                sanitize_api_error(&text)
            )));
        }
        // Accepted: from here on Graph may make the copy, so one that cannot
        // be followed is neither done nor refused.
        let monitor = response
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .and_then(|location| copy_monitor_url(location, &self.graph_api()));
        match monitor {
            Some(monitor) => Ok(Some(Box::new(GraphCopyJob {
                monitor,
                pace: self.monitor_pace,
            }))),
            None => Err(ProviderError::PartialCopy(
                "OneDrive accepted the copy, but did not say where on a Microsoft server its progress can be read, so its end was not confirmed; check the destination before copying again".to_string(),
            )),
        }
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // The search API answers outside the folder or without the hit's real
        // path, and a caller acts on that path.
        super::find_by_walk(self, path, pattern).await
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let url = format!("{}/me/drive", self.graph_api());

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Drive info failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        struct Quota {
            total: Option<u64>,
            used: Option<u64>,
            remaining: Option<u64>,
        }
        #[derive(Deserialize)]
        struct DriveInfo {
            quota: Option<Quota>,
        }

        let info: DriveInfo = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        let quota = info
            .quota
            .ok_or_else(|| ProviderError::Other("No quota info".to_string()))?;
        let total = quota.total.unwrap_or(0);
        let used = quota.used.unwrap_or(0);

        Ok(StorageInfo {
            used,
            total,
            free: quota
                .remaining
                .unwrap_or_else(|| total.saturating_sub(used)),
            versioning_bytes: None,
        })
    }

    fn supports_versions(&self) -> bool {
        true
    }

    async fn list_versions(
        &mut self,
        path: &str,
    ) -> Result<Vec<super::FileVersion>, ProviderError> {
        self.forget_the_way_to(path);
        let item_id = self.live_item_id(path).await?;

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Identity {
            display_name: Option<String>,
        }
        #[derive(Deserialize)]
        struct User {
            user: Option<Identity>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Version {
            id: String,
            last_modified_date_time: Option<String>,
            size: Option<u64>,
            last_modified_by: Option<User>,
        }
        #[derive(Deserialize)]
        struct VersionList {
            value: Vec<Version>,
            #[serde(rename = "@odata.nextLink")]
            next_link: Option<String>,
        }

        // Every page: Graph answers a collection a page at a time, with an
        // `@odata.nextLink` while more remain. A listing cut at its first
        // page would refuse a restore of an older version as not listed.
        let mut url = format!("{}/versions", self.api_item(&item_id));
        let mut value = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut budget = super::VersionListingBudget::default();
        loop {
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

            if !response.status().is_success() {
                let text = super::version_listing_text(response)
                    .await
                    .unwrap_or_default();
                return Err(ProviderError::Other(format!(
                    "List versions failed: {}",
                    sanitize_api_error(&text)
                )));
            }

            let body = super::version_listing_text(response).await?;
            budget.count(body.len(), path)?;
            let page: VersionList = serde_json::from_str(&body).map_err(|e| {
                ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
            })?;
            value.extend(page.value);
            match page.next_link {
                Some(next) if seen.insert(next.clone()) => {
                    // A new link on every page never repeats: the page count
                    // ends the listing.
                    if seen.len() >= super::VERSION_LISTING_MAX_PAGES {
                        return Err(super::version_listing_too_long(path));
                    }
                    url = super::next_page_on_api_origin(
                        &self.graph_api(),
                        &next,
                        "OneDrive versions listing",
                    )?
                }
                Some(_) => {
                    return Err(ProviderError::ParseError(
                        "OneDrive versions pagination did not advance".into(),
                    ))
                }
                None => break,
            }
        }

        // Graph documents the list newest first, the current version on top,
        // and refuses `$orderby`: its order is row 0 as every `list_versions`
        // answers. A sort by time would put a past version above a current
        // one that has no time or shares it. Graph names versions by a label
        // of the item (`1.0`, `2.0`): each id is bound to the item listed.
        // Row 0 is the item itself, bound to the label it had on top, which
        // Graph raises at every write ([`super::bound_current_row`]).
        Ok(value
            .iter()
            .enumerate()
            .map(|(row, v)| super::FileVersion {
                id: if row == 0 {
                    super::bound_current_row(&item_id, &v.id)
                } else {
                    super::bind_version_to_file(&item_id, &v.id)
                },
                modified: v.last_modified_date_time.clone(),
                size: v.size.unwrap_or(0),
                modified_by: v
                    .last_modified_by
                    .as_ref()
                    .and_then(|u| u.user.as_ref())
                    .and_then(|i| i.display_name.clone()),
                deleted: false,
            })
            .collect())
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        self.forget_the_way_to(path);
        let item_id = self.live_item_id(path).await?;
        // Graph refuses the content of the current version (live 2026-11-20:
        // 400 "You cannot get the content of the current version"): row 0 is
        // the item's own contents, read only while the label it was listed
        // with is still on top, before the body and after it.
        if let Some((listed, _)) = super::bound_current_row_of(version_id) {
            if listed != item_id {
                return Err(super::current_row_changed(path));
            }
            let on_top =
                |rows: &[super::FileVersion]| rows.first().is_some_and(|row| row.id == version_id);
            if !on_top(&self.list_versions(path).await?) {
                return Err(super::current_row_changed(path));
            }
            let response = self.item_content(&item_id).await?;
            let staged =
                super::stage_bound_current_body(response, local_path, "Download version failed")
                    .await?;
            // Dropped uncommitted on a change: the destination stays.
            if !on_top(&self.list_versions(path).await?) {
                return Err(super::current_row_changed(path));
            }
            return staged.commit().await.map_err(ProviderError::IoError);
        }
        let label = super::version_label_of_file(version_id, &item_id, path)?;
        let url = format!(
            "{}/versions/{}/content",
            self.api_item(&item_id),
            urlencoding::encode(label)
        );

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !response.status().is_success() {
            let text = super::version_listing_text(response)
                .await
                .unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Download version failed: {}",
                sanitize_api_error(&text)
            )));
        }

        super::save_version_body(response, local_path, "Download version failed").await
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if super::bound_current_row_of(version_id).is_some() {
            return Err(ProviderError::NotSupported(
                "This is already the current version".into(),
            ));
        }
        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        self.forget_the_way_to(path);
        let item_id = self.live_item_id(path).await?;
        let label = super::version_label_of_file(version_id, &item_id, path)?;
        let url = format!(
            "{}/versions/{}/restoreVersion",
            self.api_item(&item_id),
            urlencoding::encode(label)
        );

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            // restoreVersion takes no precondition: a timeout may come after
            // Graph made the version current.
            .map_err(|e| super::change_send_error(e, &format!("the restore of {path}")))?;

        if !response.status().is_success() && response.status().as_u16() != 204 {
            if let Some(unknown) =
                super::gateway_left_unknown(response.status(), &format!("the restore of {path}"))
            {
                return Err(unknown);
            }
            let text = super::version_listing_text(response)
                .await
                .unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Restore version failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Restored {} to version {}", path, version_id);
        super::confirm_version_restored(self, path, Some(&selected)).await
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        let item_id = self.live_item_id(path).await?;
        let url = format!("{}/thumbnails/0/medium/content", self.api_item(&item_id));

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(ProviderError::NotFound(
                "No thumbnail available".to_string(),
            ));
        }

        let bytes = response
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        Ok(format!(
            "data:image/jpeg;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
        ))
    }

    fn supports_permissions(&self) -> bool {
        true
    }

    async fn list_permissions(
        &mut self,
        path: &str,
    ) -> Result<Vec<super::SharePermission>, ProviderError> {
        let item_id = self.live_item_id(path).await?;
        let url = format!("{}/permissions", self.api_item(&item_id));

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "List permissions failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        struct GrantedTo {
            user: Option<GrantedUser>,
        }
        #[derive(Deserialize)]
        struct GrantedUser {
            email: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        struct Permission {
            id: Option<String>,
            roles: Option<Vec<String>>,
            granted_to_v2: Option<GrantedTo>,
        }
        #[derive(Deserialize)]
        struct PermList {
            value: Vec<Permission>,
        }

        let list: PermList = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        Ok(list
            .value
            .iter()
            .map(|p| {
                let role = p
                    .roles
                    .as_ref()
                    .and_then(|r| r.first().cloned())
                    .unwrap_or_else(|| "read".to_string());
                let target = p
                    .granted_to_v2
                    .as_ref()
                    .and_then(|g| g.user.as_ref())
                    .and_then(|u| u.email.clone())
                    .unwrap_or_default();
                super::SharePermission {
                    role,
                    target_type: if target.is_empty() {
                        "anyone".to_string()
                    } else {
                        "user".to_string()
                    },
                    target,
                }
            })
            .collect())
    }

    async fn add_permission(
        &mut self,
        path: &str,
        permission: &super::SharePermission,
    ) -> Result<(), ProviderError> {
        let item_id = self.live_item_id(path).await?;
        let url = format!("{}/invite", self.api_item(&item_id));

        let body = serde_json::json!({
            "recipients": [{
                "email": permission.target
            }],
            "roles": [permission.role],
            "requireSignIn": true
        });

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Add permission failed: {}",
                sanitize_api_error(&text)
            )));
        }

        Ok(())
    }

    fn supports_resume(&self) -> bool {
        true
    }

    async fn resume_upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        start_offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        // OneDrive resumable upload via upload session: read chunks from file, not all in memory
        let total_size = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?
            .len();
        let source = super::upload_source::UploadSource::observe(local_path).await?;
        source.ensure_size(total_size, "OneDrive upload")?;
        let local_date = source.modified_rfc3339();
        let mut file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        // One path for the session, the log and the version sweep: a
        // relative one is taken from the current folder, as the small-file
        // upload does. Unresolved, a relative upload over 4 MB went to the
        // drive root and replaced whatever had that name there.
        let path = self.absolute_path(remote_path);
        self.learn_parents(&path).await?;
        let url = format!("{}:/createUploadSession", self.api_path(&path));

        let body = serde_json::json!({
            "item": {
                "@microsoft.graph.conflictBehavior": "replace"
            }
        });

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Create upload session failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct UploadSession {
            upload_url: String,
        }

        let session: UploadSession = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        // Upload in 10MB chunks: read each chunk from file
        let chunk_size = 10 * 1024 * 1024u64;
        let mut offset = start_offset;
        let mut uploaded: Option<String> = None;

        // Seek past already-uploaded bytes
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(ProviderError::IoError)?;
        }

        while offset < total_size {
            let end = std::cmp::min(offset + chunk_size, total_size);
            let this_chunk_size = (end - offset) as usize;
            let mut chunk = vec![0u8; this_chunk_size];
            file.read_exact(&mut chunk)
                .await
                .map_err(ProviderError::IoError)?;

            // The last chunk publishes the file: refuse a mixture of two versions,
            // and release the session.
            if end == total_size {
                if let Err(error) = source.ensure_unchanged("OneDrive upload").await {
                    let _ = self.client.delete(&session.upload_url).send().await;
                    return Err(error);
                }
            }

            let content_range = format!("bytes {}-{}/{}", offset, end - 1, total_size);

            let resp = self
                .client
                .put(&session.upload_url)
                .header("Content-Range", &content_range)
                .header("Content-Length", this_chunk_size.to_string())
                .body(chunk)
                .send()
                .await
                .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

            let status = resp.status();
            if !status.is_success() && status.as_u16() != 202 {
                let text = resp.text().await.unwrap_or_default();
                return Err(ProviderError::TransferFailed(format!(
                    "Upload chunk failed ({}): {}",
                    status,
                    sanitize_api_error(&text)
                )));
            }

            // The last chunk's answer is the item the session wrote.
            if end == total_size {
                uploaded = uploaded_item_id(resp).await;
            }
            offset = end;
            if let Some(ref progress) = on_progress {
                progress(offset, total_size);
            }
        }

        info!("Resumable upload completed: {}", path);

        // As on the small-file path, before the sweep.
        if let Some(date) = local_date {
            self.keep_local_date(&path, &date).await;
        }

        // KE-B3.1: post-upload version sweep mirrors the small-file path, on
        // the path the session was created for.
        if self.no_versions {
            self.purge_versions_after_upload(uploaded.as_deref(), &path, "post-resume_upload")
                .await;
        }

        Ok(())
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: ONEDRIVE_SESSION_THRESHOLD,
            multipart_part_size: ONEDRIVE_MULTIPART_PART_SIZE,
            // Graph requires `Content-Range` to be strictly monotonic on a
            // single upload session, so parts cannot fan out in parallel.
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        }
    }

    // Shaped-graph multipart trait wiring (S2-T03).
    //
    // OneDrive (Microsoft Graph) resumable session is a near-identical
    // pattern to Google Drive:
    //   1. `begin_multipart_upload` POSTs `createUploadSession`, reads the
    //      `uploadUrl` response field, and embeds it together with
    //      `total_size` / `part_size` inside `MultipartHandle.upload_id`
    //      as JSON. The URL is the session identity for both subsequent
    //      PUTs and the abort DELETE.
    //   2. `upload_part` PUTs the chunk to the session URL with
    //      `Content-Range: bytes A-B/T`. Graph returns 202 Accepted for
    //      non-final chunks and 200/201 for the closing chunk.
    //   3. `complete_multipart_upload` is a no-op: the last PUT finalises
    //      the file. We still verify the runner committed the expected
    //      part count to surface runner bugs as typed errors.
    //   4. `abort_multipart_upload` DELETEs the session URL, best-effort.

    async fn begin_multipart_upload(
        &mut self,
        remote_path: &str,
        total_size: u64,
        _content_type: Option<&str>,
        local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        if total_size == 0 {
            return Err(ProviderError::Other(
                "OneDrive multipart upload requires non-zero total_size".to_string(),
            ));
        }

        // The same resolution as upload(): the session targets the item the
        // single-PUT path would.
        let resolved_path = self.absolute_path(remote_path);

        let upload_url = self.open_upload_session(&resolved_path).await?;
        let meta = OneDriveMultipartMeta {
            url: upload_url,
            total: total_size,
            part: onedrive_runner_part_size(total_size),
            modified: local_source_path.and_then(super::local_modified_rfc3339),
            destination: Some(resolved_path),
        };
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // DAG-P2-05: OneDrive uploadSession chunk is a single PUT with a known
    // length and no whole-part hashing, so stream the part body one bounded
    // window at a time instead of buffering the whole part in memory.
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
        if part_number == 0 {
            return Err(ProviderError::Other(
                "OneDrive upload_part requires 1-based part_number".to_string(),
            ));
        }
        let part_len = body.len();
        if part_len == 0 {
            return Err(ProviderError::Other(
                "OneDrive upload_part received empty data".to_string(),
            ));
        }
        let meta = OneDriveMultipartMeta::decode(&handle.upload_id)?;
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(part_len)
            .ok_or_else(|| ProviderError::Other("OneDrive part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "OneDrive part {} exceeds declared total: offset {} + len {} > total {}",
                part_number, offset, part_len, meta.total
            )));
        }
        let content_range = format!("bytes {}-{}/{}", offset, end - 1, meta.total);

        let resp = self
            .client
            .put(&meta.url)
            .header("Content-Range", &content_range)
            .header("Content-Length", part_len.to_string())
            .body(body.into_reqwest_body())
            .send()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        let status = resp.status().as_u16();
        // 200/201 = session finalised; 202 = Accepted (non-final chunk).
        if status != 200 && status != 201 && status != 202 {
            return Err(onedrive_error_from_response(resp, "Upload chunk failed:").await);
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
        let meta = OneDriveMultipartMeta::decode(&handle.upload_id)?;
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "OneDrive complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }
        if let (Some(date), Some(path)) = (&meta.modified, &meta.destination) {
            self.keep_local_date(path, date).await;
        }
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        let meta = OneDriveMultipartMeta::decode(&handle.upload_id)?;
        // Best-effort cancellation: DELETE on a Graph upload session
        // returns 204 on success. Any other status is ignored so the
        // abort never masks the original transfer error.
        let _ = self.client.delete(&meta.url).send().await;
        Ok(())
    }
}

/// The parent folder of an absolute path: `/a/b` is in `/a`, `/x` in `/`.
/// `rename` used to take the current folder as the parent of a one-segment
/// path, so after `cd /docs` a move of `/x` into `/docs` read as a rename in
/// place: the item stayed at the root and the call reported success.
fn parent_of_absolute(path: &str) -> String {
    path.trim_matches('/')
        .rsplit_once('/')
        .map(|(parent, _)| format!("/{parent}"))
        .unwrap_or_else(|| "/".to_string())
}

/// The folder and name a copy to `to` lands at: an absolute path from the
/// root, a relative one from `current_path`. The copy trimmed the leading
/// slash first, so after `cd /docs` a copy to `/x` landed in `/docs/x` and one
/// to `/d/x` in `/docs/d/x`.
fn copy_destination(current_path: &str, to: &str) -> (String, String) {
    let absolute = if to.starts_with('/') {
        to.to_string()
    } else {
        format!("{}/{to}", current_path.trim_end_matches('/'))
    };
    let name = absolute
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    (parent_of_absolute(&absolute), name)
}

/// The tag an `rmdir` DELETE is sent on (`If-Match`): the folder's cTag,
/// which Graph changes with its content, or, where Graph gives none (folders
/// on OneDrive for Business), its eTag. None when the read carried neither:
/// no condition, no DELETE.
fn rmdir_condition(item: &serde_json::Value) -> Option<&str> {
    ["cTag", "eTag"].iter().find_map(|key| {
        item.get(*key)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
    })
}

/// Save a drive hint where it is read, for the accounts that hold the profile: an
/// imported or moved profile has a partition row, and readers prefer it. The next
/// connection captures the hint again.
fn keep_drive_hint(
    store: &crate::credential_store::CredentialStore,
    prefix: &str,
    profile_id: &str,
    value: &str,
) {
    let key = format!("{prefix}_{profile_id}");
    if let Err(e) =
        crate::user_partitions::store_profile_credential(store, profile_id, &key, None, value)
    {
        tracing::warn!("OneDrive drive hint not saved: {e}");
    }
}

/// The times a copy's monitor is followed by.
#[derive(Clone, Copy)]
struct MonitorPace {
    /// How often the monitor is read.
    poll: std::time::Duration,
    /// The longest one read may take, its body included. A read that stalls
    /// counts as an unreadable answer; it never holds the wait.
    read: std::time::Duration,
    /// How long the monitor may answer the same thing (status and percentage)
    /// before the wait ends. A copy that moves keeps the wait open however
    /// long it runs; a job stuck in one state, or in a status Graph adds
    /// later, does not hold the paste forever.
    stall: std::time::Duration,
}
const COPY_MONITOR_PACE: MonitorPace = MonitorPace {
    poll: std::time::Duration::from_secs(1),
    read: std::time::Duration::from_secs(30),
    stall: std::time::Duration::from_secs(600),
};
/// Monitor reads in a row that may fail (network, 5xx) before the wait ends.
const COPY_MONITOR_FAILURES: u32 = 5;
/// How often a Stop is looked for while a monitor read is pending.
const COPY_MONITOR_STOP_CHECK: std::time::Duration = std::time::Duration::from_millis(20);

/// One read of the copy monitor.
enum MonitorRead {
    /// A redirect, with the `Location` it names and its JSON body, if any:
    /// Graph can end a finished copy with a 303 whose body says `completed`.
    Redirect(Option<String>, Option<serde_json::Value>),
    /// A JSON answer, or `None` when it could not be read in time.
    Answer(Option<serde_json::Value>),
    /// Graph asked for this wait (`Retry-After`) before the next read.
    Throttled(std::time::Duration),
}

/// Whether a monitor redirect goes to a drive item: its path, whatever the
/// host (Graph, `api.onedrive.com` or a SharePoint `_api`), is an API version
/// followed by `drive/items/{id}` or `drives/{id}/items/{id}` at the end. A
/// query that names such a path, as a sign-in page does, is not one.
fn redirects_to_an_item(location: Option<&str>) -> bool {
    let Some(url) = location.and_then(|location| {
        let base = reqwest::Url::parse("https://graph.microsoft.com/").ok()?;
        base.join(location).ok()
    }) else {
        return false;
    };
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let api = match segments.as_slice() {
        [api @ .., "drive", "items", _] | [api @ .., "drives", _, "items", _] => api,
        _ => return false,
    };
    api.iter().any(|segment| {
        segment
            .strip_prefix('v')
            .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Wait as long as Graph `asked` before the monitor is read again, never less
/// than the usual pace. A wait that does not fit in what is left of
/// `pace.stall`, `waited` of it gone, ends the copy's wait at once:
/// the monitor is not read before the time Graph named, up to the 300 seconds
/// `parse_retry_after` keeps of a longer one.
async fn wait_out_throttle(
    pace: MonitorPace,
    asked: std::time::Duration,
    waited: std::time::Duration,
    observer: &dyn super::ServerCopyObserver,
) -> Result<(), ProviderError> {
    let delay = asked.max(pace.poll);
    if waited + delay > pace.stall {
        return Err(ProviderError::Other(
            "Stopped waiting for the copy: the server does not let its progress be read again in time, and may still complete it".to_string(),
        ));
    }
    tokio::select! {
        () = super::copy_stop::stop_asked(observer) => {
            observer.server_job_continues();
            Err(ProviderError::Cancelled)
        }
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

/// The domains Graph serves copy monitors from: the tenant's SharePoint, the
/// consumer OneDrive hosts and Graph itself, national clouds included.
const COPY_MONITOR_DOMAINS: &[&str] = &[
    "sharepoint.com",
    "sharepoint.us",
    "sharepoint-mil.us",
    "sharepoint.cn",
    "sharepoint.de",
    "microsoftpersonalcontent.com",
    "onedrive.com",
    "live.com",
    "live.net",
    "microsoft.com",
    "microsoft.us",
    "microsoftgraph.chinacloudapi.cn",
];

/// The monitor URL a copy's `Location` names, when it is on the API's own
/// origin or, over https, on a Microsoft host: an answer must not be able to
/// send this computer's request to an unrelated or a local service.
fn copy_monitor_url(location: &str, api: &str) -> Option<String> {
    let api = reqwest::Url::parse(api).ok()?;
    let url = api.join(location).ok()?;
    let host = url.host_str()?;
    let on_microsoft = url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && COPY_MONITOR_DOMAINS.iter().any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|sub| sub.ends_with('.'))
        });
    (url.origin() == api.origin() || on_microsoft).then(|| url.to_string())
}

/// A copy Graph accepted, known by its monitor URL.
struct GraphCopyJob {
    monitor: String,
    pace: MonitorPace,
}

#[async_trait]
impl super::ServerCopyJob for GraphCopyJob {
    /// Whatever ends the wait, the job may have written the destination, so
    /// no failure is retried another way (a download and upload, or file by
    /// file).
    async fn wait(
        self: Box<Self>,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        wait_for_copy_monitor(&self.monitor, self.pace, observer)
            .await
            .map_err(|error| match error {
                ProviderError::Cancelled => ProviderError::Cancelled,
                other => ProviderError::PartialCopy(other.to_string()),
            })
    }
}

/// Wait until the Graph copy behind `monitor` ends. The monitor URL is
/// pre-authenticated and may be on another host, so no token is sent to
/// it; it is read without following redirects, because a finished copy may
/// answer with a redirect to the new item, which needs a token. A Stop ends
/// the wait, even during a read: the server may still finish the copy, which
/// the observer is told so the end of the copy says it. Each read is bounded,
/// its body included.
async fn wait_for_copy_monitor(
    monitor: &str,
    pace: MonitorPace,
    observer: &dyn super::ServerCopyObserver,
) -> Result<(), ProviderError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
    let mut failures = 0;
    // Progress is a status not seen before in this wait or a percentage
    // above the highest seen: a job that only repeats itself, or reports
    // progress that goes back and never converges, is not moving.
    let mut seen_statuses: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut best_percentage = f64::NEG_INFINITY;
    let mut unchanged_since = std::time::Instant::now();
    loop {
        if observer.should_stop() {
            observer.server_job_continues();
            return Err(ProviderError::Cancelled);
        }
        let attempt = async {
            match client.get(monitor).send().await {
                Ok(response) if response.status().is_redirection() => {
                    let location = response
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    // One that names the item is complete as it stands: its
                    // body is not waited for.
                    let body = if redirects_to_an_item(location.as_deref()) {
                        None
                    } else {
                        response.json::<serde_json::Value>().await.ok()
                    };
                    MonitorRead::Redirect(location, body)
                }
                Ok(response) if response.status().is_success() => {
                    MonitorRead::Answer(response.json::<serde_json::Value>().await.ok())
                }
                Ok(response) if onedrive_is_rate_limited(response.status().as_u16()) => {
                    match super::http_retry::parse_retry_after(&response) {
                        Some(delay) => MonitorRead::Throttled(delay),
                        None => MonitorRead::Answer(None),
                    }
                }
                Ok(_) | Err(_) => MonitorRead::Answer(None),
            }
        };
        let stop_requested = async {
            while !observer.should_stop() {
                tokio::time::sleep(COPY_MONITOR_STOP_CHECK).await;
            }
        };
        // A read that stalls on its headers or its body ends at its own
        // bound, and a Stop is honoured while it is pending.
        let read = tokio::select! {
            () = stop_requested => {
                observer.server_job_continues();
                return Err(ProviderError::Cancelled);
            }
            read = tokio::time::timeout(pace.read, attempt) => {
                read.unwrap_or(MonitorRead::Answer(None))
            }
        };
        let answer = match read {
            // Graph ends a finished copy with a redirect to the new item;
            // any other redirect proves nothing and reads as unreadable.
            MonitorRead::Redirect(location, _) if redirects_to_an_item(location.as_deref()) => {
                return Ok(());
            }
            // Any other redirect is read by its body: a `completed` status
            // there completes the copy, and no status reads as unreadable.
            MonitorRead::Redirect(_, body) => body,
            MonitorRead::Answer(answer) => answer,
            // Not a failed read: it is repeated when Graph says so, for as
            // long as a job that does not move is waited for.
            MonitorRead::Throttled(asked) => {
                wait_out_throttle(pace, asked, unchanged_since.elapsed(), observer).await?;
                continue;
            }
        };
        match answer.as_ref().and_then(|a| a["status"].as_str()) {
            Some("completed") => return Ok(()),
            Some("failed") => {
                let reason = answer
                    .as_ref()
                    .and_then(|a| a["error"]["message"].as_str())
                    .unwrap_or("no reason given");
                return Err(ProviderError::Other(format!(
                    "Copy failed on the server: {}",
                    sanitize_api_error(reason)
                )));
            }
            Some(status) => {
                failures = 0;
                let percentage = answer
                    .as_ref()
                    .and_then(|a| a["percentageComplete"].as_f64());
                let new_status = seen_statuses.insert(status.to_string());
                let new_high = percentage.is_some_and(|p| p > best_percentage);
                if let Some(p) = percentage.filter(|_| new_high) {
                    best_percentage = p;
                }
                if new_status || new_high {
                    unchanged_since = std::time::Instant::now();
                } else if unchanged_since.elapsed() >= pace.stall {
                    return Err(ProviderError::Other(format!(
                        "Stopped waiting for the copy: the server has reported it as {status} without progress for {} minutes, and may still complete it",
                        pace.stall.as_secs() / 60
                    )));
                }
            }
            None => {
                failures += 1;
                if failures >= COPY_MONITOR_FAILURES {
                    return Err(ProviderError::Other(
                        "Could not learn whether the copy finished: its progress could not be read, and the server may still complete it".to_string(),
                    ));
                }
            }
        }
        tokio::time::sleep(pace.poll).await;
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn probe_contract_onedrive_preserves_id_lookup_errors() {
        let app = axum::Router::new().fallback(axum::routing::get(|| async {
            (
                axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error":{"code":"accessDenied","message":"denied"}})),
            )
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = test_provider();
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test".into());
        let outcome = p.get_item_by_id("target").await;
        server.abort();
        assert!(
            matches!(outcome, Err(ref e) if !matches!(e, ProviderError::NotFound(_))),
            "{outcome:?}"
        );
    }

    // Both trash refusals, OneDrive's and pCloud's, rest on recognising what a
    // vendor answers: Graph's `invalidRequest` plus "special folder identifier"
    // for one, pCloud's result 1000 for the other. A predicate that matches a
    // vendor's wording has no gate of its own, and when the wording moves the
    // user gets the raw error back with nobody the wiser. This is that gate: it
    // asks both services what they answer today. Read only, it lists and writes
    // nothing, so it is safe to run against any account.
    //
    //   cargo test --release --lib live_trash_refusals -- --ignored --nocapture --test-threads=1
    //
    // Release only: debug builds resolve their data under the `aeroftp-dev`
    // leaf, so a debug run opens a different vault and fails for an unrelated
    // reason. Env: ONEDRIVE_TEST_PROFILE, PCLOUD_TEST_PROFILE.
    #[tokio::test]
    #[ignore = "live test; run explicitly"]
    async fn live_trash_refusals_still_match_their_predicates() {
        use crate::providers::types::PCloudConfig;
        use crate::providers::PCloudProvider;

        crate::credential_store::CredentialStore::init().expect("vault init failed");
        let store = crate::credential_store::CredentialStore::from_cache().expect("vault not open");
        let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store).unwrap();
        let find = |want: &str| -> String {
            profiles
                .iter()
                .find(|p| {
                    p.get("name")
                        .and_then(|v| v.as_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(want))
                })
                .and_then(|p| p.get("id").and_then(|v| v.as_str()))
                .unwrap_or_else(|| panic!("profile {want:?} not found"))
                .to_string()
        };

        let od_id = find(&std::env::var("ONEDRIVE_TEST_PROFILE").unwrap_or("OneDrive".into()));
        let (k, s) = crate::bridge_commands::resolve_oauth_client_config(&store, "onedrive");
        let mut od = OneDriveProvider::new(OneDriveConfig::new(&k, &s)).with_profile_id(&od_id);
        match od.connect().await {
            Ok(()) => {
                let out = od.list_trash().await;
                assert!(
                    matches!(&out, Err(ProviderError::NotSupported(m)) if m.contains("onedrive.live.com")),
                    "OneDrive no longer classified as an API limit: {out:?}"
                );
                eprintln!("LIVE onedrive list_trash -> {out:?}");
            }
            Err(e) => panic!("onedrive connect failed: {e}"),
        }

        let pc_id = find(&std::env::var("PCLOUD_TEST_PROFILE").unwrap_or("pCloud".into()));
        let (k, s) = crate::bridge_commands::resolve_oauth_client_config(&store, "pcloud");
        // pCloud is region-split and a token only validates against the host it
        // was minted for. The region is not on the profile: AeroFTP keeps it as
        // the vault singleton `oauth_pcloud_region`, and an absent value means
        // US. Read it the way the app does, so the test connects to the same
        // host the app would rather than to whichever one happens to be written
        // here.
        let region = store
            .get("oauth_pcloud_region")
            .ok()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "us".to_string());
        let mut pc =
            PCloudProvider::new(PCloudConfig::new(&k, &s, &region)).with_profile_id(&pc_id);
        match pc.connect().await {
            Ok(()) => {
                let listed = pc.list("/").await.map(|v| v.len());
                assert!(
                    listed.is_ok(),
                    "control call failed, the token is not valid right now: {listed:?}"
                );
                eprintln!("LIVE pcloud control list / -> {listed:?}");
                let out = pc.list_trash().await;
                assert!(
                    matches!(&out, Err(ProviderError::NotSupported(m)) if m.contains("pcloud.com")),
                    "pCloud trash refusal no longer named as an API limit: {out:?}"
                );
                eprintln!("LIVE pcloud list_trash -> {out:?}");
            }
            Err(e) => panic!("pcloud connect failed: {e}"),
        }
    }
    use super::*;

    /// After `cd /docs`, a copy to `/x` must land at the root and one to `x`
    /// in `/docs`; the copy trimmed the slash and sent both to `/docs`.
    #[test]
    fn a_copy_destination_resolves_from_the_root_or_the_current_folder() {
        let at = |to| copy_destination("/docs", to);
        assert_eq!(at("/x"), ("/".to_string(), "x".to_string()));
        assert_eq!(at("/d/x"), ("/d".to_string(), "x".to_string()));
        assert_eq!(at("x"), ("/docs".to_string(), "x".to_string()));
        assert_eq!(at("d/x"), ("/docs/d".to_string(), "x".to_string()));
        assert_eq!(
            copy_destination("/", "x"),
            ("/".to_string(), "x".to_string())
        );
    }

    #[test]
    fn the_parent_of_a_one_segment_path_is_the_root() {
        assert_eq!(parent_of_absolute("/x"), "/");
        assert_eq!(parent_of_absolute("/x/"), "/");
        assert_eq!(parent_of_absolute("/docs/y"), "/docs");
        assert_eq!(parent_of_absolute("/a/b/c"), "/a/b");
    }

    fn test_provider() -> OneDriveProvider {
        OneDriveProvider::new(OneDriveConfig::new("cid", "csec"))
    }

    fn connect_account_for_test(provider: &mut OneDriveProvider, user_id: &str, drive_id: &str) {
        provider.connected = true;
        provider.apply_drive_response(&serde_json::json!({
            "id": drive_id,
            "driveType": "personal",
            "owner": {"user": {"id": user_id, "email": "shared@example.test"}}
        }));
    }

    #[tokio::test]
    async fn onedrive_identity_uses_user_and_drive_ids_and_resume_prefers_item_drive() {
        let mut provider = test_provider();
        assert!(provider.sync_namespace_identity().is_none());

        connect_account_for_test(&mut provider, "user-a", "drive-a");
        let stable = serde_json::json!(["onedrive", "user-a", "drive-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));
        assert_eq!(
            provider
                .resume_account_for_drive(Some("item-drive"))
                .as_deref(),
            Some("item-drive")
        );
        assert!(!stable.contains("shared@example.test"));

        connect_account_for_test(&mut provider, "user-a", "drive-a");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));

        connect_account_for_test(&mut provider, "user-b", "drive-a");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        connect_account_for_test(&mut provider, "user-a", "drive-b");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        provider.apply_drive_response(&serde_json::json!({
            "owner": {"user": {"email": "fallback@example.test"}}
        }));
        assert!(provider.sync_namespace_identity().is_none());
        assert_eq!(
            provider.resume_account_for_drive(None).as_deref(),
            Some("fallback@example.test")
        );

        provider.disconnect().await.unwrap();
        assert!(provider.account_id.is_none());
        assert!(provider.drive_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
    }

    #[tokio::test]
    async fn onedrive_unauthenticated_reconnect_clears_identity() {
        let mut provider = test_provider().with_profile_id("missing-onedrive-stable-identity");
        connect_account_for_test(&mut provider, "user-a", "drive-a");
        assert!(!provider.is_authenticated());

        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_id.is_none());
        assert!(provider.drive_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.resume_account().is_none());
    }

    /// A Graph double holding the files `/a.txt` (id `A`) and `/b.txt` (id
    /// `B`) and the folder `/d` (id `D`). A PATCH of an item answers 409
    /// `nameAlreadyExists` when `patch_conflicts` and no
    /// `conflictBehavior=replace` was asked, 200 otherwise; content of a
    /// missing path answers 404 with Graph's error JSON, and the download URL
    /// of `/b.txt` has expired (401 with an error JSON). Returns a provider on
    /// it and every PATCH as `path?query`.
    async fn provider_on_graph(
        patch_conflicts: bool,
    ) -> (
        OneDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let patches: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&patches);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let refused = |status: axum::http::StatusCode, code: &str| {
                        (
                            status,
                            format!(r#"{{"error":{{"code":"{code}","message":"refused"}}}}"#),
                        )
                            .into_response()
                    };
                    if req.method() == axum::http::Method::PATCH {
                        seen.lock().unwrap().push(format!("{path}?{query}"));
                        let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                            .await
                            .unwrap();
                        if String::from_utf8_lossy(&body).contains("/missing") {
                            // Graph's 409 for a parent that is not there.
                            return refused(axum::http::StatusCode::CONFLICT, "conflict");
                        }
                        let replace = urlencoding::decode(&query)
                            .unwrap()
                            .contains("conflictBehavior=replace");
                        return if patch_conflicts && !replace {
                            refused(axum::http::StatusCode::CONFLICT, "nameAlreadyExists")
                        } else {
                            axum::Json(serde_json::json!({ "id": "A" })).into_response()
                        };
                    }
                    let item = |id: &str, name: &str, facet: &str| {
                        let mut item = serde_json::json!({
                            "id": id, "name": name, "size": 3,
                            "parentReference": { "path": "/drive/root:" },
                        });
                        item[facet] = serde_json::json!({});
                        if name == "b.txt" {
                            item["@microsoft.graph.downloadUrl"] =
                                serde_json::json!(format!("http://{addr}/expired"));
                        }
                        axum::Json(item).into_response()
                    };
                    match path.as_str() {
                        "/v1.0/me/drive/root:/a.txt" => item("A", "a.txt", "file"),
                        // Graph matches a path ignoring the case.
                        "/v1.0/me/drive/root:/A.txt" => item("A", "a.txt", "file"),
                        "/v1.0/me/drive/root:/b.txt" => item("B", "b.txt", "file"),
                        "/v1.0/me/drive/root:/d" => item("D", "d", "folder"),
                        "/expired" => {
                            refused(axum::http::StatusCode::UNAUTHORIZED, "unauthenticated")
                        }
                        _ => refused(axum::http::StatusCode::NOT_FOUND, "itemNotFound"),
                    }
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        (provider, patches)
    }

    /// The pace of the copies made here: read often, with the bounds of the
    /// app, so that a slow machine does not end a wait by itself. A test of a
    /// bound shortens that one alone.
    const TEST_PACE: MonitorPace = MonitorPace {
        poll: std::time::Duration::from_millis(5),
        ..COPY_MONITOR_PACE
    };
    /// A job that does not move is given up soon.
    const SHORT_STALL: MonitorPace = MonitorPace {
        stall: std::time::Duration::from_millis(150),
        ..TEST_PACE
    };

    /// A Graph double for a copy of `/a.txt` (id A): the copy answers 202 with
    /// a monitor URL, and the monitor answers `answers` in turn (the last one
    /// repeats). Returns the provider, the monitor reads and the
    /// Authorization headers the monitor received.
    async fn copy_double(
        answers: Vec<(u16, &'static str)>,
    ) -> (
        OneDriveProvider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let auth: Arc<Mutex<Vec<String>>> = Arc::default();
        let monitor_auth = Arc::clone(&auth);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let counted = Arc::clone(&counted);
                let monitor_auth = Arc::clone(&monitor_auth);
                let answers = answers.clone();
                async move {
                    let method = req.method().as_str().to_string();
                    let path = req.uri().path().to_string();
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/v1.0/me/drive/root:/a.txt") => axum::Json(serde_json::json!({
                            "id": "A", "name": "a.txt", "size": 3, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        ("POST", "/v1.0/me/drive/items/A/copy") => (
                            axum::http::StatusCode::ACCEPTED,
                            [("Location", format!("http://{addr}/monitor/job"))],
                        )
                            .into_response(),
                        ("GET", "/monitor/job") => {
                            if let Some(value) = req.headers().get("authorization") {
                                monitor_auth
                                    .lock()
                                    .unwrap()
                                    .push(value.to_str().unwrap_or_default().to_string());
                            }
                            let n = counted.fetch_add(1, Ordering::SeqCst);
                            let (status, body) = answers[n.min(answers.len() - 1)];
                            match status {
                                // A read that never answers its headers.
                                STALL_HEADERS => std::future::pending().await,
                                // Headers, then a body that never ends.
                                STALL_BODY => axum::response::Response::builder()
                                    .status(200)
                                    .body(axum::body::Body::from_stream(
                                        futures_util::stream::pending::<
                                            Result<bytes::Bytes, std::io::Error>,
                                        >(),
                                    ))
                                    .unwrap(),
                                // The redirect to the item, then the same.
                                ITEM_THEN_STALL => axum::response::Response::builder()
                                    .status(303)
                                    .header("Location", "/v1.0/me/drive/items/NEW")
                                    .body(axum::body::Body::from_stream(
                                        futures_util::stream::pending::<
                                            Result<bytes::Bytes, std::io::Error>,
                                        >(),
                                    ))
                                    .unwrap(),
                                // Throttled, with the wait Graph asks for: the
                                // seconds in `body`, or one.
                                429 => axum::response::Response::builder()
                                    .status(429)
                                    .header("Retry-After", if body.is_empty() { "1" } else { body })
                                    .body(axum::body::Body::empty())
                                    .unwrap(),
                                // A redirect with a body and no `Location`.
                                NO_LOCATION => axum::response::Response::builder()
                                    .status(303)
                                    .header("Content-Type", "application/json")
                                    .body(axum::body::Body::from(body))
                                    .unwrap(),
                                _ => {
                                    let status = axum::http::StatusCode::from_u16(status).unwrap();
                                    if status.is_redirection() && body.starts_with('{') {
                                        // A redirect elsewhere that carries
                                        // the job status in its body.
                                        (
                                            status,
                                            [
                                                ("Location", "/somewhere/else"),
                                                ("Content-Type", "application/json"),
                                            ],
                                            body.to_string(),
                                        )
                                            .into_response()
                                    } else if status.is_redirection() {
                                        let location = if body.is_empty() {
                                            "/v1.0/me/drive/items/NEW"
                                        } else {
                                            body
                                        };
                                        (status, [("Location", location)]).into_response()
                                    } else {
                                        (status, body.to_string()).into_response()
                                    }
                                }
                            }
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.monitor_pace = TEST_PACE;
        provider.test_access_token = Some("t".to_string());
        (provider, reads, auth)
    }

    const IN_PROGRESS: (u16, &str) = (202, r#"{"status":"inProgress","percentageComplete":40.0}"#);
    /// [`copy_double`] answers: a monitor read that stalls on its headers,
    /// or sends headers and then stalls on its body.
    const STALL_HEADERS: u16 = 599;
    const STALL_BODY: u16 = 598;
    /// A 303 to the new item whose body never ends, and a 303 without a
    /// `Location`.
    const ITEM_THEN_STALL: u16 = 597;
    const NO_LOCATION: u16 = 596;

    /// Greptile on #1752: the monitor is read only on the API's own origin or,
    /// over https, on a Microsoft host.
    #[test]
    fn a_copy_monitor_is_followed_only_on_a_microsoft_host() {
        let api = "https://graph.microsoft.com/v1.0";
        for followed in [
            "https://contoso.sharepoint.com/_api/v2.0/monitor/4A3407B5?tempauth=x",
            "https://api.onedrive.com/monitor/4sCRX",
            "https://my.microsoftpersonalcontent.com/_api/v2.0/monitor/1",
            "https://graph.microsoft.com/v1.0/monitor/1",
            "/v1.0/monitor/1",
        ] {
            assert!(
                super::copy_monitor_url(followed, api).is_some(),
                "{followed}"
            );
        }
        for refused in [
            "http://contoso.sharepoint.com/monitor/1",
            "http://contoso.sharepoint.com:443/monitor/1",
            "https://contoso.sharepoint.com:8443/monitor/1",
            "https://evilsharepoint.com/monitor/1",
            "https://sharepoint.com.example.org/monitor/1",
            "https://user@example.org/monitor/1",
            "https://contoso.sharepoint.com@example.org/monitor/1",
            "http://127.0.0.1:8080/monitor/1",
            "https://169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
            "https://",
        ] {
            assert_eq!(super::copy_monitor_url(refused, api), None, "{refused}");
        }
    }

    /// Greptile on #1752: a copy Graph accepted without a monitor that can be
    /// followed was a success nobody had confirmed. It is a partial copy,
    /// never retried another way, and no unknown host is asked.
    #[tokio::test]
    async fn an_accepted_copy_that_cannot_be_followed_is_not_a_success() {
        use crate::providers::copy_stop::fixture;
        let (elsewhere, strangers) =
            fixture::serve(|_, _| fixture::reply(200, r#"{"status":"completed"}"#)).await;
        for location in [None, Some(format!("{elsewhere}/monitor/1"))] {
            let (base, _) = fixture::serve(move |request, _| {
                if request.starts_with("POST") {
                    let mut accepted = fixture::reply(202, "");
                    if let Some(location) = &location {
                        accepted
                            .headers_mut()
                            .insert("Location", location.parse().unwrap());
                    }
                    return accepted;
                }
                let mut item = fixture::reply(
                    200,
                    r#"{"id":"A","name":"a.txt","size":3,"file":{},"parentReference":{"path":"/drive/root:"}}"#,
                );
                item.headers_mut()
                    .insert("Content-Type", "application/json".parse().unwrap());
                item
            })
            .await;
            let mut provider = test_provider();
            provider.connected = true;
            provider.api_origin_override = Some(base);
            provider.test_access_token = Some("t".to_string());
            let error = provider
                .server_side_copy("/a.txt", "/b.txt")
                .await
                .unwrap_err();
            assert!(matches!(error, ProviderError::PartialCopy(_)), "{error:?}");
            assert!(!crate::copy_fallback::should_attempt_copy_fallback(&error));
        }
        assert_eq!(strangers.count("GET"), 0);
    }

    /// CodeRabbit on #1752: a monitor read that stalls, on its headers or on
    /// its body, ends at its own bound and counts as unreadable; the wait
    /// ends after the unreadable reads it allows instead of hanging.
    #[tokio::test]
    async fn a_stalled_monitor_read_is_bounded_on_its_headers_and_its_body() {
        for stall in [STALL_HEADERS, STALL_BODY] {
            let (mut p, reads, _) = copy_double(vec![(stall, "")]).await;
            p.monitor_pace.read = std::time::Duration::from_millis(80);
            // Without the bound the first read never ends.
            let copy = p.server_side_copy("/a.txt", "/b.txt");
            let error = tokio::time::timeout(std::time::Duration::from_secs(60), copy)
                .await
                .expect("each read is bounded")
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("Could not learn whether the copy finished"),
                "{stall}: {error}"
            );
            // On a slow machine a read can end before the double sees it.
            let reads = reads.load(std::sync::atomic::Ordering::SeqCst);
            assert!(
                reads <= super::COPY_MONITOR_FAILURES as usize,
                "{stall}: {reads}"
            );
        }
    }

    /// CodeRabbit on #1752: a Stop is honoured while a monitor read is still
    /// pending, and the copy then ends saying the server may still complete
    /// it (the message the GUI shows), not that its writes stopped.
    #[tokio::test]
    async fn a_stop_during_a_stalled_read_ends_the_wait_and_says_the_job_may_complete() {
        struct Quiet;
        impl crate::transfer_event_sink::TransferEventSink for Quiet {
            fn emit_transfer_event(&self, _: crate::TransferEvent) {}
        }
        let (mut p, reads, _) = copy_double(vec![(STALL_HEADERS, "")]).await;
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let events = crate::server_copy_events::ServerCopyEvents::new(
            std::sync::Arc::new(Quiet),
            "copy-1".to_string(),
            "/a.txt",
            "/b.txt",
            std::sync::Arc::clone(&flag),
        );
        let raise = async {
            while reads.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            // From here on time moves only from one timer to the next, however
            // slow the machine is: the read never answers.
            tokio::time::pause();
            let pressed = tokio::time::Instant::now();
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            pressed
        };
        let (outcome, pressed) = tokio::join!(
            p.server_side_copy_observed("/a.txt", "/b.txt", &events),
            raise
        );
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(
            pressed.elapsed() <= super::COPY_MONITOR_STOP_CHECK * 2,
            "the Stop waited for the read: {:?}",
            pressed.elapsed()
        );
        let message = events
            .finished(Err(ProviderError::Cancelled))
            .expect_err("a stop is not a success");
        assert!(message.starts_with("Copy of /a.txt stopped"), "{message}");
        assert!(message.contains("may still complete it"), "{message}");
        assert!(!message.contains("remove "), "{message}");
    }

    /// CodeRabbit on #1752: Graph can end a finished copy with a 303 whose
    /// body says `completed`, wherever its `Location` points, or without one.
    #[tokio::test]
    async fn a_redirect_whose_body_says_completed_completes_the_copy() {
        for status in [303, NO_LOCATION] {
            let (mut p, reads, _) = copy_double(vec![(status, r#"{"status":"completed"}"#)]).await;
            p.server_side_copy("/a.txt", "/b.txt")
                .await
                .expect("a 303 whose body says completed");
            assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    /// CodeRabbit on #1752: a 303 whose body holds another status is not a
    /// finished copy: a failed job fails with its reason.
    #[tokio::test]
    async fn a_redirect_whose_body_says_failed_fails_the_copy() {
        for status in [303, NO_LOCATION] {
            let (mut p, _, _) = copy_double(vec![(
                status,
                r#"{"status":"failed","error":{"message":"quota reached"}}"#,
            )])
            .await;
            let outcome = p.server_side_copy("/a.txt", "/b.txt").await;
            assert!(
                matches!(outcome, Err(ProviderError::PartialCopy(ref m)) if m.contains("quota reached")),
                "{outcome:?}"
            );
        }
    }

    /// Review of #1752: the redirect to the new item ends the wait at once,
    /// without waiting for a body that never ends.
    #[tokio::test]
    async fn a_redirect_to_the_item_does_not_wait_for_its_body() {
        let (mut p, reads, _) = copy_double(vec![(ITEM_THEN_STALL, "")]).await;
        p.server_side_copy("/a.txt", "/b.txt")
            .await
            .expect("a 303 to the copied item");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// CodeRabbit on #1752: once Graph accepted the copy, a failure of the
    /// job, even one whose reason holds a capability phrase, is a partial
    /// copy that the copy pipeline never replays as a download and upload.
    #[tokio::test]
    async fn a_failure_after_graph_accepted_the_copy_never_falls_back() {
        let (mut p, _, _) = copy_double(vec![(
            200,
            r#"{"status":"failed","error":{"message":"server-side copy not supported for this item"}}"#,
        )])
        .await;
        let outcome =
            crate::copy_fallback::server_side_copy_with_fallback(&mut p, "/a.txt", "/b.txt").await;
        let Err(ProviderError::PartialCopy(message)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(message.contains("Copy failed on the server"), "{message}");
    }

    /// CodeRabbit on #1752: a Stop raised before Graph is asked starts no
    /// copy at all.
    #[tokio::test]
    async fn a_stop_before_the_copy_request_starts_nothing() {
        // A copy Graph accepted reports that its job goes on: the monitor
        // reads alone would not tell, the wait checks the Stop before them.
        #[derive(Default)]
        struct Stopped(std::sync::atomic::AtomicBool);
        impl crate::providers::ServerCopyObserver for Stopped {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                true
            }
            fn server_job_continues(&self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let observer = Stopped::default();
        let (mut p, reads, _) = copy_double(vec![IN_PROGRESS]).await;
        let outcome = p
            .server_side_copy_observed("/a.txt", "/b.txt", &observer)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(
            !observer.0.load(std::sync::atomic::Ordering::SeqCst),
            "Graph was asked and accepted the copy"
        );
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Review of #1752: reading the token can refresh it over the network. A
    /// Stop pressed during the read made for the copy request itself is seen
    /// before that request is sent.
    #[tokio::test]
    async fn a_stop_during_the_token_read_of_the_copy_starts_nothing() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        // The last token read of a whole copy is the copy request's own.
        let (mut p, _, _) = copy_double(vec![(303, "")]).await;
        p.server_side_copy("/a.txt", "/b.txt").await.expect("copy");
        let last_read = p.test_token_reads.load(Ordering::SeqCst);

        struct StopAtRead {
            reads: Arc<AtomicUsize>,
            at: usize,
            accepted: AtomicBool,
        }
        impl crate::providers::ServerCopyObserver for StopAtRead {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                self.reads.load(Ordering::SeqCst) >= self.at
            }
            fn server_job_continues(&self) {
                self.accepted.store(true, Ordering::SeqCst);
            }
        }
        let (mut p, _, _) = copy_double(vec![IN_PROGRESS]).await;
        let observer = StopAtRead {
            reads: Arc::clone(&p.test_token_reads),
            at: last_read,
            accepted: AtomicBool::new(false),
        };
        let outcome = p
            .server_side_copy_observed("/a.txt", "/b.txt", &observer)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(
            !observer.accepted.load(Ordering::SeqCst),
            "Graph was asked and accepted the copy"
        );
    }

    /// CodeRabbit on #1752: a redirect that names neither the item nor a
    /// completed status is unreadable; one to the item completes.
    #[tokio::test]
    async fn only_a_redirect_to_the_copied_item_completes_the_copy() {
        for elsewhere in ["/somewhere/else", "/login?next=/v1.0/me/drive/items/NEW"] {
            let (mut p, _, _) = copy_double(vec![(303, elsewhere)]).await;
            let error = p
                .server_side_copy("/a.txt", "/b.txt")
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("Could not learn whether the copy finished"),
                "{elsewhere}: {error}"
            );
        }
        let (mut p, _, _) = copy_double(vec![(303, "")]).await;
        p.server_side_copy("/a.txt", "/b.txt")
            .await
            .expect("redirect to the item");
    }

    /// CodeRabbit on #1752: the path of the redirect must be a drive item's.
    #[test]
    fn a_redirect_is_to_an_item_only_by_its_path() {
        for item in [
            "/v1.0/me/drive/items/NEW",
            "https://graph.microsoft.com/v1.0/drives/b!1/items/NEW",
            "https://api.onedrive.com/v1.0/drive/items/NEW?select=id",
            "https://contoso.sharepoint.com/sites/s/_api/v2.0/drives/b!1/items/NEW",
        ] {
            assert!(redirects_to_an_item(Some(item)), "{item}");
        }
        for other in [
            "",
            "/login?next=/items/",
            "/login?next=/v1.0/me/drive/items/NEW",
            "/login#/v1.0/me/drive/items/NEW",
            "/login/items/NEW",
            "/login/drive/items/NEW",
            "/v1.0/me/drive/items/",
            "/v1.0/me/drive/items/NEW/content",
            "/v1.0/me/lists/items/NEW",
            "https://[bad/v1.0/me/drive/items/NEW",
        ] {
            assert!(!redirects_to_an_item(Some(other)), "{other}");
        }
        assert!(!redirects_to_an_item(None));
    }

    /// #1633 follow-up: a copy is done when its monitor says so, not at the
    /// 202; the monitor gets no token.
    #[tokio::test]
    async fn a_copy_waits_for_its_monitor_to_complete() {
        let (mut p, reads, auth) = copy_double(vec![
            IN_PROGRESS,
            IN_PROGRESS,
            (200, r#"{"status":"completed","resourceId":"NEW"}"#),
        ])
        .await;
        p.server_side_copy("/a.txt", "/b.txt").await.unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(
            auth.lock().unwrap().is_empty(),
            "{:?}",
            auth.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn a_copy_that_ends_in_a_redirect_to_the_item_is_complete() {
        let (mut p, reads, _) = copy_double(vec![IN_PROGRESS, (303, "")]).await;
        p.server_side_copy("/a.txt", "/b.txt").await.unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_copy_the_server_fails_is_an_error_with_its_reason() {
        let (mut p, _, _) = copy_double(vec![
            IN_PROGRESS,
            (200, r#"{"status":"failed","error":{"code":"nameAlreadyExists","message":"An item with this name exists"}}"#),
        ])
        .await;
        let error = p
            .server_side_copy("/a.txt", "/b.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Copy failed on the server: An item with this name exists"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_monitor_that_cannot_be_read_ends_the_wait_saying_so() {
        let (mut p, reads, _) = copy_double(vec![(500, "")]).await;
        let error = p
            .server_side_copy("/a.txt", "/b.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Could not learn whether the copy finished"),
            "{error}"
        );
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            super::COPY_MONITOR_FAILURES as usize
        );
    }

    /// CodeRabbit on #1752: a throttled monitor is not read again before the
    /// wait Graph asks for, and never without a pause. A wait that does not
    /// fit in the bound ends the copy's wait, with no further read.
    #[tokio::test]
    async fn a_throttled_monitor_is_read_again_when_graph_says_so() {
        use std::sync::atomic::Ordering;
        let done = (200, r#"{"status":"completed"}"#);
        let (mut p, reads, _) = copy_double(vec![(429, "0"), done]).await;
        p.server_side_copy("/a.txt", "/b.txt")
            .await
            .expect("completed after the throttle");
        assert_eq!(reads.load(Ordering::SeqCst), 2);

        // One second asked for, more than the whole bound; then no wait asked
        // for, again and again.
        let paced = SHORT_STALL.stall.as_millis() / SHORT_STALL.poll.as_millis() + 1;
        for (answers, most_reads) in [(vec![(429, ""), done], 1), (vec![(429, "0")], paced)] {
            let (mut p, reads, _) = copy_double(answers).await;
            p.monitor_pace = SHORT_STALL;
            let error = p
                .server_side_copy("/a.txt", "/b.txt")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("Stopped waiting for the copy"), "{error}");
            assert!(error.contains("may still complete it"), "{error}");
            let reads = reads.load(Ordering::SeqCst);
            assert!(reads as u128 <= most_reads, "{reads} of {most_reads} reads");
        }
    }

    /// The wait itself: as long as asked when it fits, and a Stop ends it.
    #[tokio::test]
    async fn the_wait_of_a_throttled_monitor_is_the_one_asked_for() {
        use crate::providers::copy_stop::fixture;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let (_, seen) = fixture::serve(|_, _| fixture::reply(200, "")).await;
        let pace = SHORT_STALL;
        let asked = pace.stall - pace.poll;
        for (asked, least) in [(asked, asked), (Duration::ZERO, pace.poll)] {
            let started = Instant::now();
            wait_out_throttle(pace, asked, Duration::ZERO, seen.as_ref())
                .await
                .expect("it fits");
            assert!(started.elapsed() >= least, "{:?}", started.elapsed());
        }
        let late = wait_out_throttle(pace, asked, pace.poll * 2, seen.as_ref()).await;
        assert!(matches!(late, Err(ProviderError::Other(_))), "{late:?}");

        assert_eq!(seen.continues.load(Ordering::SeqCst), 0);
        let stop = async { seen.press_stop() };
        let wait = wait_out_throttle(pace, asked, Duration::ZERO, seen.as_ref());
        let ((), outcome) = tokio::join!(stop, wait);
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.continues.load(Ordering::SeqCst), 1);
    }

    /// Quick F8: a job that keeps answering the same non-final state ends
    /// the wait instead of holding the paste forever; a copy that moves
    /// is waited for however long it runs.
    #[tokio::test]
    async fn a_copy_stuck_in_one_state_ends_the_wait_saying_so() {
        let (mut p, _, _) = copy_double(vec![(202, r#"{"status":"waiting"}"#)]).await;
        p.monitor_pace = SHORT_STALL;
        let error = p
            .server_side_copy("/a.txt", "/b.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Stopped waiting for the copy"), "{error}");
        assert!(error.contains("may still complete it"), "{error}");
    }

    #[tokio::test]
    async fn a_copy_that_keeps_moving_is_waited_for_past_the_stall_bound() {
        // 40 reads at 5 ms each outlast the 150 ms bound, but every one moves.
        let mut answers: Vec<(u16, &'static str)> = (0..40)
            .map(|n| {
                (
                    202,
                    &*Box::leak(
                        format!(r#"{{"status":"inProgress","percentageComplete":{n}}}"#)
                            .into_boxed_str(),
                    ),
                )
            })
            .collect();
        answers.push((200, r#"{"status":"completed"}"#));
        let (mut p, reads, _) = copy_double(answers).await;
        p.monitor_pace = SHORT_STALL;
        p.server_side_copy("/a.txt", "/b.txt").await.unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 41);
    }

    /// Quick closure note on F8: progress that keeps changing but never
    /// rises past its best (a job restarting over and over) is not
    /// progress, and ends the wait like a job stuck in one state.
    #[tokio::test]
    async fn a_copy_whose_progress_keeps_going_back_ends_the_wait() {
        let answers: Vec<(u16, &'static str)> = (0..400)
            .map(|n| {
                (
                    202,
                    if n % 2 == 0 {
                        r#"{"status":"inProgress","percentageComplete":40}"#
                    } else {
                        r#"{"status":"inProgress","percentageComplete":10}"#
                    },
                )
            })
            .collect();
        let (mut p, _, _) = copy_double(answers).await;
        p.monitor_pace = SHORT_STALL;
        let error = p
            .server_side_copy("/a.txt", "/b.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Stopped waiting for the copy"), "{error}");
    }

    /// CodeRabbit on #1752: while Graph runs the copy, the connection's
    /// provider is free for a listing or a disconnect.
    #[tokio::test]
    async fn the_wait_for_graph_leaves_the_provider_free() {
        use std::sync::atomic::Ordering;
        let (p, reads, _) = copy_double(vec![(STALL_HEADERS, "")]).await;
        let provider = std::sync::Arc::new(tokio::sync::Mutex::new(
            Box::new(p) as Box<dyn StorageProvider>
        ));
        let copy = tokio::spawn(crate::transfer_dag_single_file::execute_copy_dag(
            crate::transfer_dag_single_file::CopyProviderHandle::required(std::sync::Arc::clone(
                &provider,
            )),
            "/a.txt".to_string(),
            "/b.txt".to_string(),
            std::sync::Arc::new(crate::transfer_dag::NoopDagObserver),
        ));
        while reads.load(Ordering::SeqCst) == 0 {
            assert!(!copy.is_finished(), "the monitor was never read");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let free = provider.try_lock().is_ok();
        assert!(!copy.is_finished(), "the copy is still waited for");
        assert!(free, "the wait holds the provider");
        // An unreadable monitor still ends the copy as a partial one. Its
        // reads never answer: their bounds are not waited for in real time.
        tokio::time::pause();
        let outcome = copy.await.unwrap();
        assert!(
            matches!(outcome, Err(ProviderError::PartialCopy(_))),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_for_the_monitor() {
        struct StopAfterOneRead(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl crate::providers::ServerCopyObserver for StopAfterOneRead {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                self.0.load(std::sync::atomic::Ordering::SeqCst) >= 1
            }
        }
        let (mut p, reads, _) = copy_double(vec![IN_PROGRESS]).await;
        let observer = StopAfterOneRead(std::sync::Arc::clone(&reads));
        let outcome = p
            .server_side_copy_observed("/a.txt", "/b.txt", &observer)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A share link is handed out only when what Graph states of it holds
    /// what was asked: a link it states has no password, or an expiry later
    /// than asked, is withheld, and removed only when this call made it (a
    /// link the item had before is left to its recipients). A setting Graph
    /// leaves out of a link this call made is read back from the permission,
    /// and one the permission does not state either is not taken as applied;
    /// on a link the item had, a password or an expiry Graph does not state is
    /// not the one sent. A refusal does not repeat the password sent.
    #[tokio::test]
    async fn a_onedrive_link_is_handed_out_only_as_graph_states_it() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let deleted: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&deleted);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16).await.unwrap();
                    let sent: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    // Graph's 201 for a link it made, 200 for one the item has.
                    let link = |id: &str, extra: serde_json::Value| {
                        let mut answer = serde_json::json!({
                            "id": id, "link": {"webUrl": format!("https://1drv.ms/u/{id}")}
                        });
                        for (key, value) in extra.as_object().unwrap() {
                            answer[key] = value.clone();
                        }
                        let status = if id.starts_with("NEW") {
                            axum::http::StatusCode::CREATED
                        } else {
                            axum::http::StatusCode::OK
                        };
                        (status, axum::Json(answer)).into_response()
                    };
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/v1.0/me/drive/root:/a.txt") => axum::Json(serde_json::json!({
                            "id": "A", "name": "a.txt", "size": 3, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        ("GET", "/v1.0/me/drive/items/A/permissions") => {
                            axum::Json(serde_json::json!({"value": [
                                {"id": "OLD", "link": {"webUrl": "https://1drv.ms/u/OLD"}},
                                {"id": "owner", "roles": ["owner"]}
                            ]}))
                            .into_response()
                        }
                        // The permission read back: what Graph states of it.
                        ("GET", reading)
                            if reading.starts_with("/v1.0/me/drive/items/A/permissions/") =>
                        {
                            let id = reading.rsplit('/').next().unwrap_or_default();
                            axum::Json(match id {
                                "NEW2" => serde_json::json!({"id": id, "hasPassword": true}),
                                // Contradicts the answer's password.
                                "NEW8" => serde_json::json!({
                                    "id": id,
                                    "hasPassword": false,
                                    "expirationDateTime": (chrono::Utc::now()
                                        + chrono::Duration::minutes(59))
                                    .to_rfc3339()
                                }),
                                "NEW5" => serde_json::json!({
                                    "id": id,
                                    "expirationDateTime": (chrono::Utc::now()
                                        + chrono::Duration::hours(4)
                                        - chrono::Duration::minutes(1))
                                    .to_rfc3339()
                                }),
                                _ => serde_json::json!({"id": id}),
                            })
                            .into_response()
                        }
                        ("POST", "/v1.0/me/drive/items/A/createLink") => {
                            match sent["password"].as_str() {
                                Some("echo-long-secret") => (
                                    axum::http::StatusCode::BAD_REQUEST,
                                    r#"{"error":{"code":"invalidRequest","message":"Password echo-long-secret is too weak"}}"#,
                                )
                                    .into_response(),
                                Some("new-without-pw") => {
                                    link("NEW", serde_json::json!({"hasPassword": false}))
                                }
                                Some("old-without-pw") => {
                                    link("OLD", serde_json::json!({"hasPassword": false}))
                                }
                                // Stated only when the permission is read.
                                Some("unstated-pw") => link("NEW2", serde_json::json!({})),
                                // The answer states the password, the
                                // permission read back says none.
                                Some("contra-pw") => link("NEW8", serde_json::json!({"hasPassword": true})),
                                // Stated neither in the answer nor read back.
                                Some("never-stated-pw") => link("NEW6", serde_json::json!({})),
                                // A link another client made after the
                                // item's links were read: not in them, 200.
                                Some("raced-without-pw") => {
                                    link("RACED", serde_json::json!({"hasPassword": false}))
                                }
                                // The link the item had, protected by its
                                // old password.
                                Some("old-with-pw") => {
                                    link("OLD", serde_json::json!({"hasPassword": true}))
                                }
                                Some("no-id-without-pw") => axum::Json(serde_json::json!({
                                    "link": {"webUrl": "https://1drv.ms/u/NOID"},
                                    "hasPassword": false
                                }))
                                .into_response(),
                                Some(_) => link("NEW3", serde_json::json!({"hasPassword": true})),
                                // The hours asked for pick the answer.
                                None => match sent["expirationDateTime"]
                                    .as_str()
                                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                                    .map(|at| {
                                        ((at.with_timezone(&chrono::Utc) - chrono::Utc::now())
                                            .num_minutes()
                                            + 30)
                                            / 60
                                    }) {
                                    // The link the item had, its expiry
                                    // not stated.
                                    Some(2) => link("OLD", serde_json::json!({})),
                                    // Another client's link, answered 200,
                                    // its expiry not stated.
                                    Some(3) => link("RACED", serde_json::json!({})),
                                    // A link this call made, its expiry
                                    // stated when the permission is read.
                                    Some(4) => link("NEW5", serde_json::json!({})),
                                    // A link this call made whose expiry
                                    // Graph states nowhere.
                                    Some(6) => link("NEW7", serde_json::json!({})),
                                    // A 201 naming a link the item had:
                                    // its id says it is not new.
                                    Some(5) => (
                                        axum::http::StatusCode::CREATED,
                                        axum::Json(serde_json::json!({
                                            "id": "OLD",
                                            "link": {"webUrl": "https://1drv.ms/u/OLD"}
                                        })),
                                    )
                                        .into_response(),
                                    _ => link(
                                        "NEW4",
                                        serde_json::json!({"expirationDateTime": "2099-01-01T00:00:00Z"}),
                                    ),
                                },
                            }
                        }
                        ("DELETE", deleting) => {
                            seen.lock().unwrap().push(deleting.to_string());
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let with = |password: &str| ShareLinkOptions {
            password: Some(password.into()),
            ..Default::default()
        };

        let err = provider
            .create_share_link("/a.txt", with("echo-long-secret"))
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("echo-long-secret"), "{err}");
        assert!(err.contains("400"), "{err}");

        let err = provider
            .create_share_link("/a.txt", with("new-without-pw"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("without the password") && err.contains("removed again"),
            "{err}"
        );
        assert_eq!(
            deleted.lock().unwrap().clone(),
            vec!["/v1.0/me/drive/items/A/permissions/NEW".to_string()]
        );

        let err = provider
            .create_share_link("/a.txt", with("old-without-pw"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("left in place"), "{err}");
        assert_eq!(deleted.lock().unwrap().len(), 1, "the old link stays");

        // A link the item had comes back protected: by its old password,
        // not the one sent, so it is not handed out, and stays.
        let err = provider
            .create_share_link("/a.txt", with("old-with-pw"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("known to carry") && err.contains("left in place"),
            "{err}"
        );
        // A link Graph answers with 200 is not this call's, though the
        // links read before do not hold it: it stays.
        let err = provider
            .create_share_link("/a.txt", with("raced-without-pw"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("left in place"), "{err}");
        assert_eq!(
            deleted.lock().unwrap().len(),
            1,
            "another client's link stays"
        );
        // Without an id nothing says the link is new: it is not removed.
        let err = provider
            .create_share_link("/a.txt", with("no-id-without-pw"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("gives no id"), "{err}");
        assert_eq!(deleted.lock().unwrap().len(), 1, "nothing more removed");

        let expiring = ShareLinkOptions {
            expires_in_secs: Some(3600),
            ..Default::default()
        };
        let err = provider
            .create_share_link("/a.txt", expiring)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("without the expiry"), "{err}");
        assert_eq!(
            deleted.lock().unwrap().last().map(String::as_str),
            Some("/v1.0/me/drive/items/A/permissions/NEW4")
        );
        let expiring_in = |hours: u64| ShareLinkOptions {
            expires_in_secs: Some(hours * 3600),
            ..Default::default()
        };
        // A link the item had (answered 200, or 201 under an id it had), or
        // another client's answered 200, with no expiry stated may be
        // permanent: not handed out, and it stays.
        for hours in [2, 3, 5] {
            let err = provider
                .create_share_link("/a.txt", expiring_in(hours))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("an expiry it is known to carry") && err.contains("left in place"),
                "{hours}h: {err}"
            );
        }
        assert_eq!(deleted.lock().unwrap().len(), 2, "those links stay");
        // A link this call made whose answer leaves the expiry out is read
        // back: handed out with the expiry the permission states.
        let made = provider
            .create_share_link("/a.txt", expiring_in(4))
            .await
            .unwrap();
        assert!(made.url.ends_with("/NEW5"), "{}", made.url);
        assert!(
            made.expires_at.is_some(),
            "the expiry read back is the link's"
        );
        // Stated nowhere, the expiry is not taken as applied: the link this
        // call made is removed again.
        let err = provider
            .create_share_link("/a.txt", expiring_in(6))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("an expiry it states") && err.contains("removed again"),
            "{err}"
        );
        assert_eq!(
            deleted.lock().unwrap().last().map(String::as_str),
            Some("/v1.0/me/drive/items/A/permissions/NEW7")
        );
        let err = provider
            .create_share_link("/a.txt", with("never-stated-pw"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("a password it states") && err.contains("removed again"),
            "{err}"
        );
        assert!(!err.contains("never-stated-pw"), "{err}");
        assert_eq!(
            deleted.lock().unwrap().last().map(String::as_str),
            Some("/v1.0/me/drive/items/A/permissions/NEW6")
        );

        for password in ["unstated-pw", "kept-pw"] {
            let made = provider
                .create_share_link("/a.txt", with(password))
                .await
                .unwrap();
            assert!(
                made.url.starts_with("https://1drv.ms/u/NEW"),
                "{}",
                made.url
            );
        }
        assert_eq!(deleted.lock().unwrap().len(), 4);

        // The permission read back is one snapshot: its "no password"
        // stands against the answer's password, and the new link goes.
        let err = provider
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    password: Some("contra-pw".into()),
                    expires_in_secs: Some(3600),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("without the password") && err.contains("removed again"),
            "{err}"
        );
        assert_eq!(
            deleted.lock().unwrap().last().map(String::as_str),
            Some("/v1.0/me/drive/items/A/permissions/NEW8")
        );
    }

    /// A cached shortcut read again and found pointing at another target, or
    /// gone, forgets the folders learned plain below it: they were folders of
    /// the target it had. One that still points where it did keeps them.
    #[tokio::test]
    async fn a_shortcut_pointed_elsewhere_forgets_the_plain_folders_below_it() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::any(|uri: axum::http::Uri| async move {
                let shortcut = |target: &str| {
                    axum::Json(serde_json::json!({
                        "id": "S", "name": "x", "size": 0,
                        "remoteItem": {"id": target, "folder": {"childCount": 0},
                            "parentReference": {"driveId": "drv2"}}
                    }))
                    .into_response()
                };
                match uri.path() {
                    "/v1.0/me/drive/root:/Moved" => shortcut("NEW"),
                    "/v1.0/me/drive/root:/Kept" => shortcut("SAME"),
                    _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        for (root, target) in [("moved", "OLD"), ("kept", "SAME"), ("gone", "OLD")] {
            provider
                .remote_roots
                .get_mut()
                .unwrap()
                .insert(root.into(), ("drv2".into(), target.into()));
            provider
                .plain_folders
                .get_mut()
                .unwrap()
                .insert(format!("{root}/inner"));
        }
        for path in [
            "/Moved/inner/x.txt",
            "/Kept/inner/x.txt",
            "/Gone/inner/x.txt",
        ] {
            provider
                .confirm_cached_shortcuts(path)
                .await
                .unwrap_or_else(|e| panic!("{path}: {e:?}"));
        }
        server.abort();
        let plain = provider.plain_folders.read().unwrap().clone();
        assert!(plain.contains("kept/inner"), "{plain:?}");
        assert!(!plain.contains("moved/inner"), "{plain:?}");
        assert!(!plain.contains("gone/inner"), "{plain:?}");
    }

    /// Graph refuses the content of the current version (live 2026-11-20):
    /// row 0 downloads the item itself, through the redirect Graph answers,
    /// and only while the label it was listed with is on top. A write
    /// before the download or during its body saves nothing and leaves the
    /// destination as it was; the row is never restored.
    #[tokio::test]
    async fn a_onedrive_current_row_downloads_the_item_only_as_listed() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let written = Arc::new(AtomicBool::new(false));
        let write_during_body = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (log, w, during) = (
            Arc::clone(&seen),
            Arc::clone(&written),
            Arc::clone(&write_during_body),
        );
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (log, w, during) = (Arc::clone(&log), Arc::clone(&w), Arc::clone(&during));
                async move {
                    log.lock().unwrap().push(format!("{method} {}", uri.path()));
                    let top = if w.load(Ordering::SeqCst) {
                        "4.0"
                    } else {
                        "3.0"
                    };
                    match (method.as_str(), uri.path()) {
                        ("GET", "/v1.0/me/drive/root:/f.txt") => axum::Json(serde_json::json!({
                            "id": "F1", "name": "f.txt", "size": 4, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        ("GET", "/v1.0/me/drive/items/F1/versions") => {
                            axum::Json(serde_json::json!({
                                "value": [{"id": top, "size": 4}, {"id": "2.0", "size": 3}]
                            }))
                            .into_response()
                        }
                        ("GET", "/v1.0/me/drive/items/F1/content") => {
                            if during.load(Ordering::SeqCst) {
                                w.store(true, Ordering::SeqCst);
                            }
                            (
                                axum::http::StatusCode::FOUND,
                                [("location", format!("http://{addr}/dl/F1"))],
                            )
                                .into_response()
                        }
                        ("GET", "/dl/F1") => "live".into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        let to = out.to_str().unwrap();

        let rows = provider.list_versions("/f.txt").await.expect("versions");
        let current = rows[0].id.clone();
        assert_eq!(current, super::super::bound_current_row("F1", "3.0"));
        assert_eq!(rows[1].id, "F1:2.0");
        provider
            .download_version("/f.txt", &current, to)
            .await
            .expect("row 0 downloads the item itself");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "live");

        std::fs::write(&out, "mine").unwrap();
        written.store(true, Ordering::SeqCst);
        let before = seen.lock().unwrap().len();
        let outcome = provider.download_version("/f.txt", &current, to).await;
        assert!(
            matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert!(
            !seen.lock().unwrap()[before..]
                .iter()
                .any(|l| l.ends_with("/content")),
            "a file written since its listing was read: {:?}",
            seen.lock().unwrap()
        );

        written.store(false, Ordering::SeqCst);
        write_during_body.store(true, Ordering::SeqCst);
        let outcome = provider.download_version("/f.txt", &current, to).await;
        let restored = provider.restore_version("/f.txt", &current).await;
        server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        assert!(
            matches!(&restored, Err(ProviderError::NotSupported(m)) if m.contains("already the current")),
            "{restored:?}"
        );
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("/versions/3.0/")),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// Graph lists the current version first (newest to oldest, documented).
    /// It stays row 0 even with no time of its own, its restore is refused
    /// before restoreVersion, and the past version below it still goes there.
    #[tokio::test]
    async fn a_onedrive_restore_of_the_current_version_is_refused_before_any_call() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = Arc::clone(&log);
                async move {
                    log.lock().unwrap().push(format!("{method} {}", uri.path()));
                    match (method.as_str(), uri.path()) {
                        ("GET", "/v1.0/me/drive/items/F1/versions") => axum::Json(serde_json::json!({
                            // Newest first, as documented; the current one
                            // carries no time (Graph keeps partial metadata).
                            "value": [
                                {"id": "3.0", "size": 5},
                                {"id": "2.0", "size": 3, "lastModifiedDateTime": "2026-01-02T00:00:00Z"}
                            ]
                        }))
                        .into_response(),
                        ("POST", "/v1.0/me/drive/items/F1/versions/2.0/restoreVersion") => {
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                        ("GET", "/v1.0/me/drive/root:/f.txt") => axum::Json(serde_json::json!({
                            "id": "F1", "name": "f.txt", "size": 5, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let rows: Vec<String> = provider
            .list_versions("/f.txt")
            .await
            .expect("versions")
            .into_iter()
            .map(|v| v.id)
            .collect();
        let current = super::super::bound_current_row("F1", "3.0");
        assert_eq!(rows, [current.as_str(), "F1:2.0"]);
        let refused = provider.restore_version("/f.txt", &current).await;
        let after_refusal = seen.lock().unwrap().clone();
        let restored = provider.restore_version("/f.txt", "F1:2.0").await;
        server.abort();
        assert!(
            matches!(&refused, Err(ProviderError::NotSupported(m)) if m.contains("already the current")),
            "{refused:?}"
        );
        assert!(
            after_refusal.iter().all(|r| r.starts_with("GET ")),
            "{after_refusal:?}"
        );
        // The double lists the earlier current contents after the restore it
        // answered with success: the request went out, and the restore is not
        // reported done.
        assert!(
            matches!(&restored, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
            "{restored:?}"
        );
        assert!(
            seen.lock()
                .unwrap()
                .contains(&"POST /v1.0/me/drive/items/F1/versions/2.0/restoreVersion".to_string()),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// D1: a shortcut cached before another client removed it (and made a
    /// plain folder under its name) is not trusted by a version action: the
    /// path is read again in this drive, so the file now at the path is the
    /// one listed, and the drive the shortcut pointed to is never asked.
    #[tokio::test]
    async fn a_version_action_reads_again_past_a_shortcut_removed_after_caching() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = Arc::clone(&log);
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let file = |id: &str, size: u64| {
                        axum::Json(serde_json::json!({
                            "id": id, "name": "f.txt", "size": size, "file": {},
                            "parentReference": { "path": "/drive/root:/Shared" },
                        }))
                        .into_response()
                    };
                    let versions = || {
                        axum::Json(serde_json::json!({
                            "value": [{"id": "1.0", "size": 4, "lastModifiedDateTime": "2026-01-01T00:00:00Z"}]
                        }))
                        .into_response()
                    };
                    match (method.as_str(), target.as_str()) {
                        ("GET", "/v1.0/me/drive/root:/Shared/f.txt") => file("MINE", 4),
                        ("GET", "/v1.0/drives/DRV/items/OLDROOT:/f.txt") => file("THEIRS", 9),
                        ("GET", "/v1.0/me/drive/items/MINE/versions")
                        | ("GET", "/v1.0/drives/DRV/items/THEIRS/versions") => versions(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        provider
            .remote_roots
            .get_mut()
            .unwrap()
            .insert("Shared".into(), ("DRV".into(), "OLDROOT".into()));

        let rows = provider.list_versions("/Shared/f.txt").await;
        server.abort();
        let rows: Vec<String> = rows.expect("versions").into_iter().map(|v| v.id).collect();
        assert_eq!(
            rows,
            [super::super::bound_current_row("MINE", "1.0")],
            "the file at the path now is listed"
        );
        let seen = seen.lock().unwrap();
        assert!(
            !seen.iter().any(|l| l.contains("/drives/DRV/")),
            "the drive of the removed shortcut was asked: {seen:?}"
        );
    }

    /// A versions listing whose every page names a new `@odata.nextLink`
    /// ends at the page limit with an error. A restore Graph applied whose
    /// confirming listing answers 401 is reported applied but unconfirmed,
    /// so nothing sends it again: one POST.
    #[tokio::test]
    async fn an_endless_listing_stops_and_an_applied_restore_is_sent_once() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let restored = Arc::new(AtomicBool::new(false));
        let pages = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let (log, done, served) = (Arc::clone(&seen), Arc::clone(&restored), Arc::clone(&pages));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (log, done, served, base) =
                    (Arc::clone(&log), Arc::clone(&done), Arc::clone(&served), base.clone());
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let row = |id: &str| serde_json::json!({"id": id, "size": 3,
                        "lastModifiedDateTime": "2026-01-02T00:00:00Z"});
                    match (method.as_str(), uri.path()) {
                        ("GET", "/v1.0/me/drive/items/E1/versions") => {
                            let n = served.fetch_add(1, Ordering::SeqCst);
                            axum::Json(serde_json::json!({ "value": [row("1.0")],
                                "@odata.nextLink": format!("{base}/v1.0/me/drive/items/E1/versions?$skiptoken=t{n}") }))
                            .into_response()
                        }
                        ("GET", "/v1.0/me/drive/items/F1/versions") => {
                            if done.load(Ordering::SeqCst) {
                                return axum::http::StatusCode::UNAUTHORIZED.into_response();
                            }
                            axum::Json(serde_json::json!({ "value": [row("2.0"), row("1.0")] }))
                                .into_response()
                        }
                        ("POST", "/v1.0/me/drive/items/F1/versions/1.0/restoreVersion") => {
                            done.store(true, Ordering::SeqCst);
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                        ("GET", "/v1.0/me/drive/root:/endless.txt") => axum::Json(serde_json::json!({
                            "id": "E1", "name": "endless.txt", "size": 3, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        ("GET", "/v1.0/me/drive/root:/f.txt") => axum::Json(serde_json::json!({
                            "id": "F1", "name": "f.txt", "size": 3, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let endless = provider.list_versions("/endless.txt").await;
        assert!(
            matches!(&endless, Err(ProviderError::TransferFailed(m)) if m.contains("200 pages")),
            "{endless:?}"
        );
        assert_eq!(
            pages.load(Ordering::SeqCst),
            super::super::VERSION_LISTING_MAX_PAGES
        );
        let outcome = provider.restore_version("/f.txt", "F1:1.0").await;
        server.abort();
        let error = outcome.expect_err("an unconfirmed restore is not reported done");
        assert!(super::super::was_applied(&error), "{error:?}");
        let posts = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("POST "))
            .count();
        assert_eq!(posts, 1);
    }

    /// Graph answers the versions a page at a time, with an
    /// `@odata.nextLink`: every page is read, so a version on the second
    /// page is listed and restored, not refused as missing.
    #[tokio::test]
    async fn a_onedrive_version_on_a_later_page_is_listed_and_restored() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let restored = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let (log, done) = (Arc::clone(&seen), Arc::clone(&restored));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (log, done, base) = (Arc::clone(&log), Arc::clone(&done), base.clone());
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let restored = done.load(Ordering::SeqCst);
                    match (method.as_str(), target.as_str()) {
                        ("GET", "/v1.0/me/drive/items/F1/versions") => {
                            let mut value = vec![
                                serde_json::json!({"id": "3.0", "size": 5, "lastModifiedDateTime": "2026-01-03T00:00:00Z"}),
                                serde_json::json!({"id": "2.0", "size": 3, "lastModifiedDateTime": "2026-01-02T00:00:00Z"}),
                            ];
                            if restored {
                                value.insert(0, serde_json::json!({"id": "4.0", "size": 2, "lastModifiedDateTime": "2026-01-04T00:00:00Z"}));
                            }
                            axum::Json(serde_json::json!({
                                "value": value,
                                "@odata.nextLink": format!("{base}/v1.0/me/drive/items/F1/versions?$skiptoken=p2"),
                            }))
                            .into_response()
                        }
                        ("GET", "/v1.0/me/drive/items/F1/versions?$skiptoken=p2") => {
                            axum::Json(serde_json::json!({
                                "value": [{"id": "1.0", "size": 2, "lastModifiedDateTime": "2026-01-01T00:00:00Z"}]
                            }))
                            .into_response()
                        }
                        ("POST", "/v1.0/me/drive/items/F1/versions/1.0/restoreVersion") => {
                            done.store(true, Ordering::SeqCst);
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                        ("GET", "/v1.0/me/drive/root:/f.txt") => axum::Json(serde_json::json!({
                            "id": "F1", "name": "f.txt", "size": if restored { 2 } else { 5 }, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let rows: Vec<String> = provider
            .list_versions("/f.txt")
            .await
            .expect("versions")
            .into_iter()
            .map(|v| v.id)
            .collect();
        let current = super::super::bound_current_row("F1", "3.0");
        assert_eq!(rows, [current.as_str(), "F1:2.0", "F1:1.0"]);
        let outcome = provider.restore_version("/f.txt", "F1:1.0").await;
        server.abort();
        // Restored, and not confirmed: Graph answers 204 and lists no hash.
        assert!(
            matches!(&outcome, Err(e) if crate::providers::was_applied(e) && e.to_string().contains("could not be confirmed")),
            "{outcome:?}"
        );
        assert!(
            seen.lock()
                .unwrap()
                .contains(&"POST /v1.0/me/drive/items/F1/versions/1.0/restoreVersion".to_string()),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// A restore Graph took, whose confirming read then fails with 401, is
    /// posted once and comes back applied. An auth-shaped error would
    /// otherwise send MCP to reload the credential and run the restore again
    /// over any edit made since; an applied error keeps the pooled session
    /// and is never retried (`ai_core::mcp_impl`,
    /// `an_applied_operation_is_never_run_again_whatever_its_text`).
    #[tokio::test]
    async fn a_restore_confirmed_by_a_401_is_applied_and_posted_once() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let (flag, log) = (Arc::clone(&done), Arc::clone(&seen));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (done, log) = (Arc::clone(&flag), Arc::clone(&log));
                async move {
                    log.lock().unwrap().push(format!("{method} {}", uri.path()));
                    let row = |id: &str| {
                        serde_json::json!({"id": id, "size": 3,
                        "lastModifiedDateTime": "2026-01-02T00:00:00Z"})
                    };
                    match (method.as_str(), uri.path()) {
                        ("GET", "/v1.0/me/drive/items/F1/versions") => {
                            if done.load(Ordering::SeqCst) {
                                return axum::http::StatusCode::UNAUTHORIZED.into_response();
                            }
                            axum::Json(serde_json::json!({ "value": [row("2.0"), row("1.0")] }))
                                .into_response()
                        }
                        ("POST", "/v1.0/me/drive/items/F1/versions/1.0/restoreVersion") => {
                            done.store(true, Ordering::SeqCst);
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                        ("GET", "/v1.0/me/drive/root:/f.txt") => axum::Json(serde_json::json!({
                            "id": "F1", "name": "f.txt", "size": 3, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let outcome = provider.restore_version("/f.txt", "F1:1.0").await;
        server.abort();
        let posts = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("POST"))
            .count();
        assert_eq!(posts, 1, "{outcome:?} {:?}", seen.lock().unwrap());
        assert!(
            matches!(&outcome, Err(e) if super::super::was_applied(e)),
            "{outcome:?}"
        );
        // MCP decides from this very error whether to reload the credential
        // and run the restore again: it keeps the session and runs nothing.
        let Err(error) = &outcome else { unreachable!() };
        assert_eq!(
            crate::ai_core::mcp_impl::pooled_session_action(error),
            crate::ai_core::mcp_impl::PooledSessionAction::KeepSession,
            "{error}"
        );
    }

    /// A nextLink on another origin is refused before any request: the
    /// bearer token goes only to the configured Graph API, never to a host an
    /// answer names. Every paged Graph listing (children, versions) is checked.
    #[tokio::test]
    async fn a_next_link_outside_the_graph_api_is_refused_and_gets_no_token() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let foreign_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&foreign_hits);
        let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let foreign_base = format!("http://{}", foreign.local_addr().unwrap());
        let sink = axum::Router::new().fallback(axum::routing::any(move || {
            hits.fetch_add(1, Ordering::SeqCst);
            async { axum::Json(serde_json::json!({ "value": [] })) }
        }));
        let sink_server = tokio::spawn(async move { axum::serve(foreign, sink).await.ok() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri| {
                let foreign_base = foreign_base.clone();
                async move {
                    if uri.path().ends_with("/children") || uri.path().ends_with("/versions") {
                        axum::Json(serde_json::json!({
                            "value": [{"id": "2.0", "name": "2.0", "size": 3, "lastModifiedDateTime": "2026-01-02T00:00:00Z"}],
                            "@odata.nextLink": format!("{foreign_base}{}?$skiptoken=p2", uri.path()),
                        }))
                        .into_response()
                    } else if uri.path() == "/v1.0/me/drive/root:/f.txt" {
                        axum::Json(serde_json::json!({
                            "id": "F1", "name": "f.txt", "size": 3, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response()
                    } else {
                        axum::http::StatusCode::NOT_FOUND.into_response()
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let children = provider.list_children("ROOT", "/").await;
        let versions = provider.list_versions("/f.txt").await;
        server.abort();
        sink_server.abort();
        for outcome in [children.map(|_| ()), versions.map(|_| ())] {
            assert!(
                matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("outside the configured API")),
                "{outcome:?}"
            );
        }
        assert_eq!(foreign_hits.load(Ordering::SeqCst), 0);
    }

    /// A OneDrive version is a label of its item (`2.0`): listed bound to
    /// item F1, it is refused once the path names item F2 (a replacement
    /// with its own `2.0`), before any request for a version. The item is
    /// read from the server, not from the id cached when the versions were
    /// listed: F1 moved away and F2 put at the path leaves F1 in the cache.
    /// A version body answered 206 is not the whole version: the destination
    /// keeps its bytes. The 200 answer is written whole.
    #[tokio::test]
    async fn a_onedrive_version_is_bound_to_its_item_and_needs_its_whole_body() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let at_path: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("F2"));
        let (log, item) = (Arc::clone(&seen), Arc::clone(&at_path));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (log, item) = (Arc::clone(&log), Arc::clone(&item));
                async move {
                    log.lock().unwrap().push(format!("{method} {}", uri.path()));
                    match uri.path() {
                        "/v1.0/me/drive/root:/f.txt" => axum::Json(serde_json::json!({
                            "id": *item.lock().unwrap(), "name": "f.txt", "size": 5, "file": {},
                            "parentReference": { "path": "/drive/root:" },
                        }))
                        .into_response(),
                        "/v1.0/me/drive/items/F1/versions/2.0/content" => {
                            (axum::http::StatusCode::OK, "whole").into_response()
                        }
                        "/v1.0/me/drive/items/F3/versions/2.0/content" => (
                            axum::http::StatusCode::PARTIAL_CONTENT,
                            [("content-range", "bytes 0-1/5")],
                            "wh",
                        )
                            .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        std::fs::write(&out, "mine").unwrap();
        let to = out.to_str().unwrap();
        // Listed from F1, cached as F1; the server now has F2 at the path.
        assert!(provider
            .download_version("/f.txt", "F1:2.0", to)
            .await
            .is_err());
        assert!(provider.restore_version("/f.txt", "F1:2.0").await.is_err());
        assert!(provider
            .download_version("/f.txt", "2.0", to)
            .await
            .is_err());
        let versions_asked = |seen: &Mutex<Vec<String>>| {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|r| r.contains("/versions"))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            versions_asked(&seen)
                .iter()
                .filter(|r| r.contains("/items/F1/"))
                .count(),
            0,
            "{:?}",
            seen.lock().unwrap()
        );
        // None of the three refusals read a version's contents, of F1 or of
        // F2, and the destination still holds what it held.
        assert!(
            !seen.lock().unwrap().iter().any(|r| r.starts_with("GET")
                && r.contains("/versions/")
                && r.ends_with("/content")),
            "{:?}",
            seen.lock().unwrap()
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        *at_path.lock().unwrap() = "F3";
        let partial = provider.download_version("/f.txt", "F3:2.0", to).await;
        assert!(
            matches!(&partial, Err(ProviderError::TransferFailed(m)) if m.contains("not the whole version")),
            "{partial:?}"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        *at_path.lock().unwrap() = "F1";
        provider
            .download_version("/f.txt", "F1:2.0", to)
            .await
            .expect("the whole version");
        server.abort();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "whole");
    }

    /// Graph refuses a move onto a taken name with 409 `nameAlreadyExists`,
    /// which reached the caller as a generic error (CLI exit 99, live on
    /// 2026-09-26) instead of AlreadyExists (exit 9), the one sync and
    /// `mkdir -p` handle.
    #[tokio::test]
    async fn a_rename_graph_refuses_for_a_taken_name_is_already_exists() {
        let (mut provider, _) = provider_on_graph(true).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
    }

    /// Graph answers 409 for other conflicts than a taken name, a missing
    /// parent among them: only `nameAlreadyExists` is AlreadyExists (exit
    /// 9), which says something sits at the destination.
    #[tokio::test]
    async fn only_name_already_exists_is_a_taken_name() {
        let (mut provider, _) = provider_on_graph(false).await;
        let outcome = provider.rename("/a.txt", "/missing/b.txt").await;
        assert!(
            outcome.is_err() && !matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
    }

    /// `replace` asks Graph to replace the item at the destination
    /// (`@microsoft.graph.conflictBehavior=replace`), one request: CLI `edit`
    /// failed with `nameAlreadyExists` (live on 2026-09-26).
    #[tokio::test]
    async fn replace_asks_graph_to_replace_the_destination() {
        let (mut provider, patches) = provider_on_graph(true).await;
        assert!(provider.supports_atomic_replace().await.unwrap());
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        let patches = patches.lock().unwrap().clone();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert!(
            urlencoding::decode(&patches[0])
                .unwrap()
                .contains("@microsoft.graph.conflictBehavior=replace"),
            "{patches:?}"
        );
    }

    /// A replace that only changes the letter case finds the source itself
    /// at `to` (Graph matches paths ignoring the case) and sent the PATCH
    /// with `conflictBehavior=replace`, naming the item as its own conflict.
    /// It is the rename's PATCH, with no conflict behaviour.
    #[tokio::test]
    async fn a_case_only_replace_patches_without_replace() {
        let (mut provider, patches) = provider_on_graph(false).await;
        provider.replace("/a.txt", "/A.txt").await.expect("replace");
        let patches = patches.lock().unwrap().clone();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert!(
            !urlencoding::decode(&patches[0])
                .unwrap()
                .contains("conflictBehavior"),
            "{patches:?}"
        );
    }

    /// With `conflictBehavior=replace` Graph would put a file in place of a
    /// whole folder, or a folder in place of a file: both are refused before
    /// any PATCH.
    #[tokio::test]
    async fn a_replace_across_file_and_folder_sends_no_patch() {
        let (mut provider, patches) = provider_on_graph(false).await;
        for (from, to) in [("/a.txt", "/d"), ("/d", "/b.txt")] {
            let outcome = provider.replace(from, to).await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{from} -> {to}: {outcome:?}"
            );
        }
        {
            let seen_patches = patches.lock().unwrap().clone();
            assert!(seen_patches.is_empty(), "{:?}", seen_patches);
        }
    }

    /// Onto its own path a rename has nothing to move, and a replace must not
    /// name the item as its own conflict: no PATCH is sent.
    #[tokio::test]
    async fn a_rename_or_replace_onto_its_own_path_sends_no_patch() {
        let (mut provider, patches) = provider_on_graph(false).await;
        provider.rename("/a.txt", "/a.txt").await.expect("rename");
        provider.replace("/a.txt", "/a.txt").await.expect("replace");
        {
            let seen_patches = patches.lock().unwrap().clone();
            assert!(seen_patches.is_empty(), "{:?}", seen_patches);
        }
    }

    /// A download of a missing file returned Graph's error JSON as the
    /// file's content (`cat` printed `{"error":{"code":"itemNotFound"...`,
    /// live on 2026-09-26). The status is read before the body.
    #[tokio::test]
    async fn a_download_of_a_missing_file_is_not_found_not_its_content() {
        let (mut provider, _) = provider_on_graph(false).await;
        let outcome = provider.download_to_bytes("/gone.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
    }

    /// A download to a file whose download URL answers an error wrote the
    /// error JSON into the local file and reported success.
    #[tokio::test]
    async fn a_refused_download_writes_no_local_file() {
        let (mut provider, _) = provider_on_graph(false).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("b.txt");
        let outcome = provider
            .download("/b.txt", local.to_str().unwrap(), None)
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(!local.exists(), "{:?}", std::fs::read_to_string(&local));
    }

    #[tokio::test]
    async fn ehud_mkdir_resolves_live_parent_instead_of_reusing_a_stale_id() {
        use axum::{
            http::{Method, StatusCode},
            routing::any,
            Json, Router,
        };
        use serde_json::json;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = Router::new().fallback(any(move |request: axum::extract::Request| {
            let seen = seen.clone();
            async move {
                let method = request.method().clone();
                let path = request.uri().path().to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                match (method, path.as_str()) {
                    (Method::GET, "/v1.0/me/drive/root:/parent") => (
                        StatusCode::OK,
                        Json(json!({"id":"live-parent","name":"parent","size":0,"folder":{}})),
                    ),
                    (Method::POST, "/v1.0/me/drive/items/live-parent/children") => {
                        (StatusCode::CREATED, Json(json!({"id":"new-child"})))
                    }
                    (Method::POST, "/v1.0/me/drive/root/children") => {
                        (StatusCode::CREATED, Json(json!({"id":"root-child"})))
                    }
                    _ => (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error":{"code":"itemNotFound"}})),
                    ),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());
        p.current_path = "/parent".into();
        for path in ["/parent/child", "relative-child"] {
            p.mkdir(path)
                .await
                .expect("mkdir must re-resolve the existing parent");
        }
        p.mkdir("/root-child").await.unwrap();
        let paths = requests.lock().unwrap();
        assert_eq!(paths.iter().filter(|p| p.starts_with("GET ")).count(), 2);
        assert_eq!(paths.iter().filter(|p| p.starts_with("POST ")).count(), 3);
        assert!(!paths.iter().any(|p| p.contains("deleted-parent-id")));
        assert!(paths.last().unwrap().contains("/root/children"));
        server.abort();
    }

    /// Only the vault's own answer makes a link: any other failure leaves a folder,
    /// and a walk that lists it fails as it would have.
    #[tokio::test]
    async fn another_failure_of_a_shortcut_leaves_it_a_folder() {
        use axum::{http::StatusCode, routing::any, Json, Router};
        use serde_json::json;
        for (status, body) in [
            (
                StatusCode::BAD_REQUEST,
                json!({"error": {"code": "invalidRequest", "message": "Bad filter"}}),
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error": {"code": "activityLimitReached", "message": "Slow down"}}),
            ),
        ] {
            let listing = json!({"value": [{"id": "S", "name": "Shared", "size": 0, "remoteItem": {"id": "T",
                "folder": {"childCount": 0}, "parentReference": {"driveId": "drv2"}}}]});
            let app = Router::new().fallback(any(move |request: axum::extract::Request| {
                let listing = listing.clone();
                let body = body.clone();
                async move {
                    if request.uri().path() == "/v1.0/me/drive/root/children" {
                        (StatusCode::OK, Json(listing))
                    } else {
                        (status, Json(body))
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let mut p = OneDriveProvider::new(OneDriveConfig {
                client_id: "fixture".into(),
                client_secret: "fixture".into(),
            });
            p.api_origin_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("fixture".into());
            p.current_item_id = "root".into();
            p.current_path = "/".into();
            let listed = p
                .list(".")
                .await
                .expect("the listing does not fail on the probe");
            assert!(listed[0].is_dir && !listed[0].is_symlink, "{status}");
            server.abort();
        }
    }

    /// A Personal Vault is a folder shortcut that cannot be listed: it reads as
    /// a link, so a walk leaves it alone. An empty shortcut that lists stays a
    /// folder, and one that reads as non-empty is not asked.
    #[tokio::test]
    async fn a_shortcut_that_cannot_be_listed_reads_as_a_link() {
        use axum::{http::StatusCode, routing::any, Json, Router};
        use serde_json::json;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let shortcut = |id: &str, name: &str, target: &str, children: i32| {
            json!({"id": id, "name": name, "size": 0, "remoteItem": {"id": target,
                "folder": {"childCount": children}, "parentReference": {"driveId": "drv2"}}})
        };
        let listing = json!({"value": [
            shortcut("V", "Personal Vault", "VAULT", 0),
            {"id": "U", "name": "Uncounted", "size": 0, "remoteItem": {"id": "VAULT",
                "folder": {}, "parentReference": {"driveId": "drv2"}}},
            shortcut("E", "Empty", "EMPTY", 0),
            shortcut("F", "Full", "FULL", 3),
        ]});
        let app = Router::new().fallback(any(move |request: axum::extract::Request| {
            let seen = seen.clone();
            let listing = listing.clone();
            async move {
                let path = request.uri().path().to_string();
                seen.lock().unwrap().push(path.clone());
                match path.as_str() {
                    "/v1.0/me/drive/root/children" => (StatusCode::OK, Json(listing)),
                    "/v1.0/drives/drv2/items/VAULT/children" => (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"code": "invalidRequest", "message": "ObjectHandle is Invalid"}})),
                    ),
                    _ => (StatusCode::OK, Json(json!({"value": []}))),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());
        p.current_item_id = "root".into();
        p.current_path = "/".into();

        let listed = p
            .list(".")
            .await
            .expect("the listing does not fail on the vault");
        let link = |name: &str| {
            let entry = listed.iter().find(|e| e.name == name).unwrap();
            assert!(entry.is_dir, "{name}");
            entry.is_symlink
        };
        assert!(link("Personal Vault"));
        assert!(link("Uncounted"));
        assert!(!link("Empty"));
        assert!(!link("Full"));
        let asked = requests.lock().unwrap();
        assert!(!asked.iter().any(|p| p.contains("/FULL/")), "{asked:?}");
        server.abort();
    }

    /// A shortcut whose target stalls stays a folder and does not hold up the
    /// listing of its parent.
    #[tokio::test]
    async fn a_stalled_shortcut_stays_a_folder() {
        use axum::{http::StatusCode, routing::any, Json, Router};
        use serde_json::json;
        let listing = json!({"value": [{
            "id": "SLOW", "name": "Slow", "size": 0,
            "remoteItem": {"id": "SLOW", "folder": {"childCount": 0}, "parentReference": {"driveId": "drv2"}}
        }]});
        let app = Router::new().fallback(any(move |request: axum::extract::Request| {
            let listing = listing.clone();
            async move {
                if request.uri().path() == "/v1.0/me/drive/root/children" {
                    return (StatusCode::OK, Json(listing));
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                (StatusCode::OK, Json(json!({"value": []})))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());
        p.current_item_id = "root".into();
        p.current_path = "/".into();

        let started = std::time::Instant::now();
        let listed = p.list(".").await.unwrap();
        server.abort();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_dir && !listed[0].is_symlink);
    }

    /// A folder of many empty shortcuts asks them side by side, within the
    /// limit, and the listing keeps its order.
    #[tokio::test]
    async fn empty_shortcuts_are_asked_side_by_side_and_keep_their_order() {
        use axum::{http::StatusCode, routing::any, Json, Router};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let probes: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let (seen_running, seen_peak, seen_probes) =
            (running.clone(), peak.clone(), probes.clone());
        let names: Vec<String> = (0..20).map(|i| format!("S{i:02}")).collect();
        let listing = json!({"value": names.iter().map(|name| json!({
            "id": name, "name": name, "size": 0,
            "remoteItem": {"id": name, "folder": {"childCount": 0}, "parentReference": {"driveId": "drv2"}},
        })).collect::<Vec<_>>()});
        let app = Router::new().fallback(any(move |request: axum::extract::Request| {
            let listing = listing.clone();
            let running = seen_running.clone();
            let peak = seen_peak.clone();
            let probes = seen_probes.clone();
            async move {
                let path = request.uri().path().to_string();
                if path == "/v1.0/me/drive/root/children" {
                    return (StatusCode::OK, Json(listing));
                }
                probes.lock().unwrap().push(path.clone());
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                // One past the first batch cannot be read.
                if path.contains("/S12/") {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"code": "invalidRequest", "message": "ObjectHandle is Invalid"}})),
                    );
                }
                (StatusCode::OK, Json(json!({"value": []})))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());
        p.current_item_id = "root".into();
        p.current_path = "/".into();

        let listed = p.list(".").await.unwrap();
        assert_eq!(
            listed.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
            names
        );
        for entry in &listed {
            assert!(entry.is_dir, "{}", entry.name);
            assert_eq!(entry.is_symlink, entry.name == "S12", "{}", entry.name);
        }
        let mut asked = probes.lock().unwrap().clone();
        asked.sort();
        let expected: Vec<String> = names
            .iter()
            .map(|name| format!("/v1.0/drives/drv2/items/{name}/children"))
            .collect();
        assert_eq!(asked, expected, "each shortcut asked once");
        let peak = peak.load(Ordering::SeqCst);
        assert!((2..=SHORTCUT_PROBES).contains(&peak), "{peak}");
        server.abort();
    }

    /// A name OneDrive cannot hold is a path that is not there, with no request:
    /// Graph would answer it with a 400, and `rm -f` would fail on it.
    #[tokio::test]
    async fn a_name_onedrive_cannot_hold_is_not_found() {
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some("http://127.0.0.1:9".into());
        p.test_access_token = Some("fixture".into());
        assert!(matches!(
            p.stat("/folder/a:b.txt").await,
            Err(ProviderError::NotFound(_))
        ));
    }

    /// Requested 114: a file rewritten while its chunks go up is not published
    /// as a mixture of two versions. The last chunk, which commits, never leaves,
    /// and the session is released.
    #[tokio::test]
    async fn a_file_rewritten_during_a_session_upload_is_not_published() {
        rewritten_during_a_session_upload(11 * 1024 * 1024 + 1).await;
    }

    /// The same size is not the same file: the date gives the rewrite away.
    #[tokio::test]
    async fn a_same_size_rewrite_during_the_upload_is_not_published() {
        rewritten_during_a_session_upload(11 * 1024 * 1024).await;
    }

    async fn rewritten_during_a_session_upload(rewritten: usize) {
        use axum::{response::IntoResponse, routing::any, Json, Router};
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![b'a'; 11 * 1024 * 1024]).unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let origin: Arc<Mutex<String>> = Arc::default();
        let (requests, rewrite, session_origin) = (seen.clone(), local.clone(), origin.clone());
        let app = Router::new().fallback(any(move |req: axum::extract::Request| {
            let (requests, rewrite, origin) =
                (requests.clone(), rewrite.clone(), session_origin.clone());
            async move {
                let path = req.uri().path().to_string();
                requests
                    .lock()
                    .unwrap()
                    .push(format!("{} {path}", req.method()));
                if path.ends_with(":/createUploadSession") {
                    let url = format!("{}/session", origin.lock().unwrap());
                    return Json(serde_json::json!({"uploadUrl": url})).into_response();
                }
                if path == "/session" && req.method() == axum::http::Method::PUT {
                    // An answer before the body is read resets the connection
                    // on Windows.
                    axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    // `write` moves the modification time as well as the
                    // bytes. The same-size case needs that date to move.
                    // The different-size case puts the old date back, so
                    // a size check that disappeared would let this pass.
                    let original_modified =
                        std::fs::metadata(&rewrite).unwrap().modified().unwrap();
                    std::fs::write(&rewrite, vec![b'b'; rewritten]).unwrap();
                    let stamp = if rewritten == 11 * 1024 * 1024 {
                        std::time::SystemTime::now() + std::time::Duration::from_secs(3600)
                    } else {
                        original_modified
                    };
                    std::fs::File::options()
                        .write(true)
                        .open(&rewrite)
                        .unwrap()
                        .set_modified(stamp)
                        .unwrap();
                    return (
                        axum::http::StatusCode::ACCEPTED,
                        Json(serde_json::json!({"nextExpectedRanges": []})),
                    )
                        .into_response();
                }
                axum::http::StatusCode::NO_CONTENT.into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *origin.lock().unwrap() = format!("http://{addr}");
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());

        let original_modified = std::fs::metadata(&local).unwrap().modified().unwrap();
        let outcome = p
            .resume_upload(local.to_str().unwrap(), "/big.bin", 0, None)
            .await;
        server.abort();
        let error = outcome
            .expect_err("a file that changed is not published")
            .to_string();
        let after = std::fs::metadata(&local).unwrap().modified().unwrap();
        if rewritten == 11 * 1024 * 1024 {
            assert_ne!(
                after, original_modified,
                "the same-size case moves the date"
            );
            assert!(error.contains("modification time moved"), "{error}");
            assert!(!error.contains("became"), "{error}");
        } else {
            assert_eq!(
                after, original_modified,
                "the different-size case keeps the original date"
            );
            assert!(error.contains("became"), "{error}");
            assert!(!error.contains("modification time"), "{error}");
        }
        let requests = seen.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.as_str() == "PUT /session")
                .count(),
            1,
            "{requests:?}"
        );
        assert!(
            requests.iter().any(|r| r == "DELETE /session"),
            "{requests:?}"
        );
    }

    /// #368 (Ehud): a folder reached through a shortcut ("Add shortcut to My
    /// files", or a shared folder) lives in another drive. Graph answers
    /// `itemNotFound` to a create or a listing addressed to the shortcut's own
    /// id, so every operation under it must go to the target drive, while an
    /// operation on the shortcut itself stays on the shortcut.
    #[tokio::test]
    async fn ehud_368_mkdir_and_list_inside_a_shortcut_address_the_target_drive() {
        use axum::{
            http::{Method, StatusCode},
            routing::any,
            Json, Router,
        };
        use serde_json::json;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = Router::new().fallback(any(move |request: axum::extract::Request| {
            let seen = seen.clone();
            async move {
                let method = request.method().clone();
                let path = request.uri().path().to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                let shortcut = json!({
                    "id": "SHORTCUT", "name": "Shared", "size": 0,
                    "remoteItem": {"id": "TARGET", "folder": {}, "parentReference": {"driveId": "drv2"}}
                });
                match (method, path.as_str()) {
                    (Method::GET, "/v1.0/me/drive/root:/Shared") => (StatusCode::OK, Json(shortcut)),
                    (Method::POST, "/v1.0/drives/drv2/items/TARGET/children")
                    | (Method::POST, "/v1.0/drives/drv2/items/INNER/children") => {
                        (StatusCode::CREATED, Json(json!({"id": "NEW"})))
                    }
                    (Method::GET, "/v1.0/drives/drv2/items/TARGET/children") => (
                        StatusCode::OK,
                        Json(json!({"value": [{"id": "INNER", "name": "inner", "size": 0, "folder": {}}]})),
                    ),
                    (Method::GET, "/v1.0/drives/drv2/items/TARGET:/inner") => (
                        StatusCode::OK,
                        Json(json!({"id": "INNER", "name": "inner", "size": 0, "folder": {},
                            "parentReference": {"driveId": "drv2"}})),
                    ),
                    (Method::GET, "/v1.0/drives/drv2/items/INNER/children") => (
                        StatusCode::OK,
                        Json(json!({"value": [{"id": "F1", "name": "f.txt", "size": 3, "file": {}}]})),
                    ),
                    // Removing the shortcut removes the link in this drive.
                    (Method::DELETE, "/v1.0/me/drive/items/SHORTCUT") => {
                        (StatusCode::NO_CONTENT, Json(serde_json::Value::Null))
                    }
                    // The shortcut's own id and a path through it are not
                    // the folder, which is what Graph answers.
                    _ => (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error": {"code": "itemNotFound", "message": "Item not found"}})),
                    ),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let fixture = || {
            let mut p = OneDriveProvider::new(OneDriveConfig {
                client_id: "fixture".into(),
                client_secret: "fixture".into(),
            });
            p.api_origin_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("fixture".into());
            p
        };

        let mut p = fixture();
        p.mkdir("/Shared/aeroftp-bench")
            .await
            .expect("mkdir inside a shortcut");
        let listed = p.list("/Shared").await.expect("list a shortcut");
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_dir && listed[0].name == "inner", "{listed:?}");
        p.mkdir("/Shared/inner/deeper")
            .await
            .expect("mkdir two levels under a shortcut");
        // A second create straight into the shortcut looks it up again: the
        // shortcut's own path must still name the shortcut, or the delete
        // below would reach the shared folder.
        p.mkdir("/Shared/second").await.expect("mkdir again");

        // A fresh session that goes straight below the shortcut.
        let mut fresh = fixture();
        let inner = fresh
            .list("/Shared/inner")
            .await
            .expect("list below a shortcut never visited");
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].name, "f.txt");
        assert_eq!(
            inner[0].metadata.get("id").map(String::as_str),
            Some("drv2/F1")
        );

        // Deleting the shortcut itself deletes the link, never the shared
        // folder it points to.
        p.delete("/Shared").await.expect("delete the shortcut");
        // A folder made again under that name is not taken for the old one.
        assert!(p.remote_root_of("Shared").is_none());
        assert!(p.remote_root_of("Shared/inner").is_none());

        let paths = requests.lock().unwrap();
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("/me/drive/items/SHORTCUT/children")),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"DELETE /v1.0/me/drive/items/SHORTCUT".to_string()),
            "{paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.starts_with("DELETE /v1.0/drives/")),
            "{paths:?}"
        );
        server.abort();
    }

    /// CodeRabbit on #1370: the content GET, the simple upload and the
    /// upload session build their address with no lookup of their own, so
    /// on a fresh session a file under a shortcut not yet met was addressed
    /// in this drive. They learn the shortcut first.
    #[tokio::test]
    async fn ehud_368_content_and_uploads_under_an_unmet_shortcut_reach_the_target_drive() {
        use axum::http::{Method, StatusCode};
        let answer = |method: &Method, path: &str| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Shared") => (
                StatusCode::OK,
                serde_json::json!({
                    "id": "SHORTCUT", "name": "Shared", "size": 0,
                    "remoteItem": {"id": "TARGET", "folder": {}, "parentReference": {"driveId": "drv2"}}
                }),
            ),
            (&Method::GET, "/v1.0/drives/drv2/items/TARGET:/x.bin:/content") => {
                (StatusCode::OK, serde_json::json!("abc"))
            }
            (&Method::PUT, "/v1.0/drives/drv2/items/TARGET:/x.bin:/content") => (
                StatusCode::CREATED,
                serde_json::json!({"id": "X", "name": "x.bin", "size": 3, "file": {}}),
            ),
            (&Method::POST, "/v1.0/drives/drv2/items/TARGET:/x.bin:/createUploadSession") => (
                StatusCode::OK,
                serde_json::json!({"uploadUrl": "{base}/upload/session"}),
            ),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": {"code": "itemNotFound", "message": "Item not found"}}),
            ),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("x.bin");
        std::fs::write(&local, b"abc").unwrap();

        // Each on a fresh session: nothing known about the shortcut yet.
        let (mut p, requests, server) = graph_fixture(answer).await;
        let bytes = p
            .download_to_bytes("/Shared/x.bin")
            .await
            .expect("content under the shortcut");
        assert!(!bytes.is_empty());
        server.abort();
        assert!(!requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("/me/drive/root:/Shared/")));

        let (mut p, requests, server) = graph_fixture(answer).await;
        p.upload(local.to_str().unwrap(), "/Shared/x.bin", None)
            .await
            .expect("upload under the shortcut");
        server.abort();
        assert!(requests
            .lock()
            .unwrap()
            .contains(&"PUT /v1.0/drives/drv2/items/TARGET:/x.bin:/content".to_string()));

        let (mut p, requests, server) = graph_fixture(answer).await;
        let session = p
            .open_upload_session("/Shared/x.bin")
            .await
            .expect("upload session under the shortcut");
        server.abort();
        assert!(session.ends_with("/upload/session"), "{session}");
        assert!(!requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("/me/drive/root:/Shared/")));
    }

    /// Learning the shortcuts costs one lookup per folder per session: a
    /// folder already known as a plain one costs no request more.
    #[tokio::test]
    async fn an_upload_sends_the_date_its_bytes_had() {
        use axum::{response::IntoResponse, routing::any, Json, Router};
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("f");
        std::fs::write(&local, b"f").unwrap();
        let dated = |secs: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let set_date = |path: &std::path::Path, secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(dated(secs))
                .unwrap();
        };
        // 2021-03-04T05:06:07Z
        set_date(&local, 1_614_834_367);
        let patches: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let (seen, rewrite) = (patches.clone(), local.clone());
        let app = Router::new().fallback(any(move |req: axum::extract::Request| {
            let (seen, rewrite) = (seen.clone(), rewrite.clone());
            async move {
                let method = req.method().clone();
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap();
                if method == axum::http::Method::PATCH {
                    seen.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap());
                } else if method == axum::http::Method::PUT {
                    // A rewrite after the bytes left.
                    std::fs::File::options()
                        .write(true)
                        .open(&rewrite)
                        .unwrap()
                        .set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                        )
                        .unwrap();
                }
                Json(serde_json::json!({"id": "F", "name": "f", "size": 1, "file": {}}))
                    .into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());

        p.upload(local.to_str().unwrap(), "/f", None)
            .await
            .expect("upload");
        server.abort();

        let patches = patches.lock().unwrap();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert_eq!(
            patches[0]["fileSystemInfo"]["lastModifiedDateTime"],
            "2021-03-04T05:06:07Z"
        );
    }

    #[tokio::test]
    async fn a_known_plain_folder_costs_no_extra_lookup_before_an_upload() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Docs") => (
                StatusCode::OK,
                serde_json::json!({"id": "DOCS", "name": "Docs", "size": 0, "folder": {}}),
            ),
            (&Method::PUT, _) => (
                StatusCode::CREATED,
                serde_json::json!({"id": "F", "name": "f", "size": 1, "file": {}}),
            ),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": {"code": "itemNotFound"}}),
            ),
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("f");
        std::fs::write(&local, b"f").unwrap();
        for name in ["/Docs/a.txt", "/Docs/b.txt"] {
            p.upload(local.to_str().unwrap(), name, None)
                .await
                .expect("upload");
        }
        server.abort();
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /v1.0/me/drive/root:/Docs",
                "PUT /v1.0/me/drive/root:/Docs/a.txt:/content",
                "PATCH /v1.0/me/drive/root:/Docs/a.txt",
                "PUT /v1.0/me/drive/root:/Docs/b.txt:/content",
                "PATCH /v1.0/me/drive/root:/Docs/b.txt",
            ]
        );
    }

    /// CodeRabbit on #1370 (older than it, on main too): an upload over
    /// 4 MB went to `resume_upload` with the path as given, and a relative
    /// one was never taken from the current folder, so after `cd /Docs` the
    /// session was opened at the drive root, with `replace`, over whatever
    /// had that name there.
    #[tokio::test]
    async fn a_relative_upload_over_4_mb_opens_its_session_in_the_current_folder() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Docs")
            | (&Method::GET, "/v1.0/me/drive/items/DOCS") => (
                StatusCode::OK,
                serde_json::json!({"id": "DOCS", "name": "Docs", "size": 0, "folder": {}}),
            ),
            (&Method::POST, p)
                if p.starts_with("/v1.0/me/drive/root:/Docs/")
                    && p.ends_with(":/createUploadSession") =>
            {
                (
                    StatusCode::OK,
                    serde_json::json!({"uploadUrl": "{base}/upload/session"}),
                )
            }
            (&Method::PUT, "/upload/session") => (
                StatusCode::CREATED,
                serde_json::json!({"id": "X", "name": "x.bin", "size": 1, "file": {}}),
            ),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": {"code": "itemNotFound"}}),
            ),
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![7u8; 4 * 1024 * 1024 + 1]).unwrap();
        p.cd("/Docs").await.expect("cd");
        p.upload(local.to_str().unwrap(), "x.bin", None)
            .await
            .expect("relative upload over 4 MB");
        p.resume_upload(local.to_str().unwrap(), "y.bin", 0, None)
            .await
            .expect("relative resumable upload");
        server.abort();
        let seen = requests.lock().unwrap();
        for name in ["x.bin", "y.bin"] {
            assert!(
                seen.contains(&format!(
                    "POST /v1.0/me/drive/root:/Docs/{name}:/createUploadSession"
                )),
                "{seen:?}"
            );
            assert!(
                !seen
                    .iter()
                    .any(|r| r.contains(&format!("/me/drive/root:/{name}"))),
                "{seen:?}"
            );
        }
    }

    /// CodeRabbit on #1370: a parent lookup that failed for another reason
    /// than "not there" (a 503, a 429) was read as "no shortcut", so the
    /// request went to this drive and came back as a 404 instead of the
    /// error the caller can retry. It is that error, and nothing is sent.
    #[tokio::test]
    async fn a_failing_parent_lookup_is_that_error_and_sends_nothing() {
        use axum::http::{Method, StatusCode};
        let answer = |method: &Method, path: &str| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Shared") => (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": {"code": "serviceNotAvailable", "message": "Service unavailable"}}),
            ),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": {"code": "itemNotFound"}}),
            ),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let small = dir.path().join("x.bin");
        std::fs::write(&small, b"abc").unwrap();
        let fetched = dir.path().join("fetched.bin");

        let (mut p, requests, server) = graph_fixture(answer).await;
        let outcomes = [
            p.download_to_bytes("/Shared/x.bin").await.map(|_| ()),
            p.upload(small.to_str().unwrap(), "/Shared/x.bin", None)
                .await,
            p.open_upload_session("/Shared/x.bin").await.map(|_| ()),
            p.download("/Shared/x.bin", fetched.to_str().unwrap(), None)
                .await,
        ];
        server.abort();
        for outcome in &outcomes {
            assert!(
                matches!(outcome, Err(e) if !matches!(e, ProviderError::NotFound(_))),
                "{outcome:?}"
            );
        }
        let seen = requests.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|r| r.starts_with("PUT") || r.starts_with("POST") || r.ends_with(":/content")),
            "{seen:?}"
        );
    }

    /// Graph fixture answering every request with `answer(method, path)` and
    /// recording `METHOD path`.
    async fn graph_fixture(
        answer: fn(&axum::http::Method, &str) -> (axum::http::StatusCode, serde_json::Value),
    ) -> (
        OneDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{routing::any, Json, Router};
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // `{base}` in an answer becomes the server's own origin, for a link
        // Graph gives absolute (`@odata.nextLink`).
        let base = format!("http://{addr}");
        let app = Router::new().fallback(any(move |request: axum::extract::Request| {
            let seen = seen.clone();
            let base = base.clone();
            async move {
                let method = request.method().clone();
                let path = request.uri().path().to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                // Read the whole request before answering: a reply sent
                // while an upload body is still arriving closes the
                // connection under it, and on Windows the client then fails
                // with "error sending request" instead of reading the reply.
                let _ = axum::body::to_bytes(request.into_body(), usize::MAX).await;
                let (status, body) = answer(&method, &path);
                let body: serde_json::Value =
                    serde_json::from_str(&body.to_string().replace("{base}", &base)).unwrap();
                (status, Json(body))
            }
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut p = OneDriveProvider::new(OneDriveConfig {
            client_id: "fixture".into(),
            client_secret: "fixture".into(),
        });
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("fixture".into());
        (p, requests, server)
    }

    /// Round 2 of the 4.2.1 review: `rmdir` was `delete`, and Graph's DELETE
    /// sends a folder to the recycle bin with everything in it. The folder is
    /// read first: `folder.childCount` above zero refuses it, with no DELETE
    /// sent; an empty one is deleted.
    #[tokio::test]
    async fn rmdir_reads_the_folder_and_refuses_one_that_holds_anything() {
        fn full(
            method: &axum::http::Method,
            path: &str,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            graph_folder_answer(method, path, 2)
        }
        fn empty(
            method: &axum::http::Method,
            path: &str,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            graph_folder_answer(method, path, 0)
        }
        let (mut p, requests, server) = graph_fixture(full).await;
        let refused = p.rmdir("/d").await;
        assert!(
            matches!(refused, Err(ProviderError::DirectoryNotEmpty(_))),
            "{refused:?}"
        );
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("DELETE ")),
            "{:?}",
            requests.lock().unwrap()
        );
        server.abort();

        let (mut p, requests, server) = graph_fixture(empty).await;
        p.rmdir("/d").await.expect("an empty folder goes");
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r == "DELETE /v1.0/me/drive/items/D"),
            "{:?}",
            requests.lock().unwrap()
        );
        server.abort();
    }

    /// CodeRabbit on #979: an empty folder whose read carried no eTag was
    /// deleted without `If-Match`, so a child added after the read went with
    /// it. No eTag, no DELETE.
    #[tokio::test]
    async fn rmdir_sends_no_delete_without_an_etag() {
        fn no_etag(
            method: &axum::http::Method,
            path: &str,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            let (status, mut body) = graph_folder_answer(method, path, 0);
            if let Some(map) = body.as_object_mut() {
                map.remove("eTag");
            }
            (status, body)
        }
        let (mut p, requests, server) = graph_fixture(no_etag).await;
        assert!(p.rmdir("/d").await.is_err());
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("DELETE ")),
            "{:?}",
            requests.lock().unwrap()
        );
        server.abort();
    }

    /// CodeRabbit on #979: a folder's eTag need not change when a child is
    /// added, its cTag does. The DELETE is conditioned on the cTag when Graph
    /// gives one, on the eTag only where it gives none.
    #[test]
    fn rmdir_conditions_the_delete_on_the_ctag_first() {
        let both = serde_json::json!({ "eTag": "\"e\"", "cTag": "\"c\"" });
        assert_eq!(rmdir_condition(&both), Some("\"c\""));
        let business = serde_json::json!({ "eTag": "\"e\"" });
        assert_eq!(rmdir_condition(&business), Some("\"e\""));
        let neither = serde_json::json!({ "eTag": "" });
        assert_eq!(rmdir_condition(&neither), None);
    }

    /// Graph for a folder `d` (id `D`) with `children` children.
    fn graph_folder_answer(
        method: &axum::http::Method,
        path: &str,
        children: u64,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use axum::http::StatusCode;
        match (method.as_str(), path) {
            ("GET", "/v1.0/me/drive/root:/d") | ("GET", "/v1.0/me/drive/items/D") => (
                StatusCode::OK,
                serde_json::json!({
                    "id": "D", "name": "d", "eTag": "\"etag-1\"",
                    "folder": { "childCount": children },
                    "parentReference": { "path": "/drive/root:" },
                }),
            ),
            ("DELETE", "/v1.0/me/drive/items/D") => {
                (StatusCode::NO_CONTENT, serde_json::Value::Null)
            }
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error":{"code":"itemNotFound"}}),
            ),
        }
    }

    /// A restore whose versions listing fails sends nothing: without the
    /// listing the current row cannot be told, and `F1:3.0` may be the
    /// current version itself.
    #[tokio::test]
    async fn a_restore_whose_listing_fails_sends_no_restore() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/f.txt") => (
                StatusCode::OK,
                serde_json::json!({ "id": "F1", "name": "f.txt", "size": 3, "file": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/items/F1/versions") => (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": { "code": "generalException" } }),
            ),
            _ => (StatusCode::NO_CONTENT, serde_json::Value::Null),
        })
        .await;
        let outcome = p.restore_version("/f.txt", "F1:3.0").await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("no restore was sent")),
            "{outcome:?}"
        );
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|r| r.starts_with("POST ")),
            "{requests:?}"
        );
        server.abort();
    }

    /// A shortcut `Shared` learned earlier, then removed by another client
    /// and made again as a plain folder: a delete of `/Shared/f.txt` reads
    /// the shortcut again (one request), finds a plain folder, and deletes
    /// the file in this drive, never the one in the drive the shortcut
    /// pointed to.
    #[tokio::test]
    async fn a_shortcut_removed_after_caching_is_never_acted_through() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Shared") => (
                StatusCode::OK,
                serde_json::json!({ "id": "SH", "name": "Shared", "folder": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/root:/Shared/f.txt") => (
                StatusCode::OK,
                serde_json::json!({ "id": "MINE", "name": "f.txt", "size": 3, "file": {} }),
            ),
            (&Method::DELETE, _) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        p.remote_roots
            .get_mut()
            .unwrap()
            .insert("Shared".into(), ("DRV".into(), "OLDROOT".into()));
        p.delete("/Shared/f.txt").await.expect("delete");
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /v1.0/me/drive/root:/Shared",
                "GET /v1.0/me/drive/root:/Shared/f.txt",
                "DELETE /v1.0/me/drive/items/MINE",
            ]
        );
        server.abort();
    }

    /// A shortcut still in place costs one request, its own lookup, and the
    /// file under it is addressed in the drive it points to.
    #[tokio::test]
    async fn a_cached_shortcut_still_in_place_costs_one_request() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Shared") => (
                StatusCode::OK,
                serde_json::json!({ "id": "SH", "name": "Shared", "remoteItem": {
                    "id": "TGT", "folder": {}, "parentReference": { "driveId": "DRV" } } }),
            ),
            (&Method::GET, "/v1.0/drives/DRV/items/TGT:/f.txt") => (
                StatusCode::OK,
                serde_json::json!({ "id": "THEIRS", "name": "f.txt", "size": 3, "file": {} }),
            ),
            (&Method::DELETE, _) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        p.remote_roots
            .get_mut()
            .unwrap()
            .insert("Shared".into(), ("DRV".into(), "TGT".into()));
        p.delete("/Shared/f.txt").await.expect("delete");
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /v1.0/me/drive/root:/Shared",
                "GET /v1.0/drives/DRV/items/TGT:/f.txt",
                "DELETE /v1.0/drives/DRV/items/THEIRS",
            ]
        );
        server.abort();
    }

    /// Graph paths are case-insensitive: a shortcut learned as `Shared` and a
    /// plain folder known as `shared` from an earlier upload are one folder,
    /// so a delete of `/shared/f.txt` reads the shortcut again and acts in
    /// the drive it points to, not in this drive.
    #[tokio::test]
    async fn a_shortcut_is_one_folder_under_any_spelling() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/shared") => (
                StatusCode::OK,
                serde_json::json!({ "id": "SH", "name": "Shared", "remoteItem": {
                    "id": "TGT", "folder": {}, "parentReference": { "driveId": "DRV" } } }),
            ),
            (&Method::GET, "/v1.0/drives/DRV/items/TGT:/f.txt") => (
                StatusCode::OK,
                serde_json::json!({ "id": "THEIRS", "name": "f.txt", "size": 3, "file": {} }),
            ),
            (&Method::DELETE, _) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        p.remote_roots
            .get_mut()
            .unwrap()
            .insert("Shared".into(), ("DRV".into(), "TGT".into()));
        p.plain_folders.get_mut().unwrap().insert("shared".into());
        p.delete("/shared/f.txt").await.expect("delete");
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /v1.0/me/drive/root:/shared",
                "GET /v1.0/drives/DRV/items/TGT:/f.txt",
                "DELETE /v1.0/drives/DRV/items/THEIRS",
            ]
        );
        server.abort();
    }

    /// A folder made inside `/Shared` goes where the live item says: into
    /// the plain folder that replaced a cached shortcut, in this drive; into
    /// the shortcut's target while the shortcut is still there.
    #[tokio::test]
    async fn a_folder_is_made_in_the_live_container_of_a_cached_shortcut_path() {
        use axum::http::{Method, StatusCode};
        type Answer = fn(&Method, &str) -> (StatusCode, serde_json::Value);
        fn rest(method: &Method) -> (StatusCode, serde_json::Value) {
            if method == Method::POST {
                (
                    StatusCode::CREATED,
                    serde_json::json!({ "id": "NEW", "name": "new", "folder": {} }),
                )
            } else {
                (
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": { "code": "itemNotFound" } }),
                )
            }
        }
        let replaced: Answer = |method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Shared") => (
                StatusCode::OK,
                serde_json::json!({ "id": "SH", "name": "Shared", "folder": {} }),
            ),
            _ => rest(method),
        };
        let in_place: Answer = |method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/Shared") => (
                StatusCode::OK,
                serde_json::json!({ "id": "SH", "name": "Shared", "remoteItem": {
                    "id": "TGT", "folder": {}, "parentReference": { "driveId": "DRV" } } }),
            ),
            _ => rest(method),
        };
        for (answer, container) in [
            (replaced, "POST /v1.0/me/drive/items/SH/children"),
            (in_place, "POST /v1.0/drives/DRV/items/TGT/children"),
        ] {
            let (mut p, requests, server) = graph_fixture(answer).await;
            p.remote_roots
                .get_mut()
                .unwrap()
                .insert("Shared".into(), ("DRV".into(), "TGT".into()));
            let made = p.mkdir("/Shared/new").await;
            server.abort();
            let requests = requests.lock().unwrap().clone();
            assert!(made.is_ok(), "{made:?} {requests:?}");
            let posts: Vec<&String> = requests.iter().filter(|r| r.starts_with("POST ")).collect();
            assert_eq!(posts, [container], "{requests:?}");
        }
    }

    /// Another client trashed `/docs/a.txt` and made a new one: the id cached
    /// here names the trashed item, Graph answers its DELETE 404, and delete
    /// read that as done while the live file stayed. The 404 now forgets the
    /// cached subtree and deletes the item a fresh lookup of the path finds.
    #[tokio::test]
    async fn a_delete_on_a_stale_cached_id_deletes_the_live_item() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/docs/a.txt") => (
                StatusCode::OK,
                serde_json::json!({ "id": "NEW", "name": "a.txt", "size": 3, "file": {} }),
            ),
            (&Method::DELETE, "/v1.0/me/drive/items/NEW") => {
                (StatusCode::NO_CONTENT, serde_json::Value::Null)
            }
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        p.delete("/docs/a.txt")
            .await
            .expect("the live item is deleted");
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /v1.0/me/drive/root:/docs/a.txt",
                "DELETE /v1.0/me/drive/items/NEW",
            ]
        );
        server.abort();
    }

    /// The same 404 when the path is really gone: NotFound, which the fresh
    /// lookup says, and never a "Deleted" for an item nobody removed.
    #[tokio::test]
    async fn a_delete_whose_path_is_gone_is_not_found() {
        let (mut p, requests, server) = graph_fixture(|_, _| {
            (
                axum::http::StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            )
        })
        .await;
        let outcome = p.delete("/docs/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        // The folder is looked up once, in case it is a shortcut (#368).
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "GET /v1.0/me/drive/root:/docs/a.txt",
                "GET /v1.0/me/drive/root:/docs",
            ]
        );
        server.abort();
    }

    /// The purge after a delete took the first recycle-bin item of that
    /// name, from any folder: `delete_permanent(/new/a.txt)` hard-deleted a
    /// trashed `/old/a.txt`. It takes the item trashed from the path's own
    /// folder, of the exact name, and nothing when that folder is gone.
    #[tokio::test]
    async fn a_permanent_delete_takes_the_trashed_item_of_its_own_folder() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root:/new") => (
                StatusCode::OK,
                serde_json::json!({ "id": "NEWDIR", "name": "new", "size": 0, "folder": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/special/deleted/children") => (
                StatusCode::OK,
                serde_json::json!({ "value": [
                    { "id": "T-OLD", "name": "a.txt", "parentReference": { "id": "OLDDIR" } },
                    { "id": "T-CASE", "name": "A.txt", "parentReference": { "id": "NEWDIR" } },
                    { "id": "T-NEW", "name": "a.txt", "parentReference": { "id": "NEWDIR" } },
                ] }),
            ),
            (&Method::DELETE, _) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        assert!(p.delete_permanent("/new/a.txt").await.expect("purge"));
        assert!(!p.delete_permanent("/gone/a.txt").await.expect("no folder"));
        let deletes: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("DELETE"))
            .cloned()
            .collect();
        assert_eq!(deletes, ["DELETE /v1.0/me/drive/items/T-NEW"]);
        server.abort();
    }

    /// Two generations of `a.txt` trashed from the same folder: the recycle
    /// bin cannot tell which one the path was, and neither is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_two_trashed_items_of_one_name() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root") => (
                StatusCode::OK,
                serde_json::json!({ "id": "ROOT", "name": "root", "size": 0, "folder": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/special/deleted/children") => (
                StatusCode::OK,
                serde_json::json!({ "value": [
                    { "id": "T1", "name": "a.txt", "parentReference": { "id": "ROOT" } },
                    { "id": "T2", "name": "a.txt", "parentReference": { "id": "ROOT" } },
                ] }),
            ),
            (&Method::DELETE, _) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        let outcome = p.delete_permanent("/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("2 items")),
            "{outcome:?}"
        );
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("DELETE")),
            "{:?}",
            requests.lock().unwrap()
        );
        server.abort();
    }

    /// #368 live run: on OneDrive Personal Graph does not expose the recycle
    /// bin (400 `invalidRequest`, "special folder identifier"), and the purge
    /// answered `Ok(false)`, "no trash", so a benchmark folder stayed in the
    /// bin without a word. That 400 is the limit, said as one; any other 400
    /// or a 404 stays "nothing found to purge".
    #[tokio::test]
    async fn a_purge_on_a_drive_without_a_reachable_recycle_bin_says_so() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root") => (
                StatusCode::OK,
                serde_json::json!({ "id": "ROOT", "name": "root", "size": 0, "folder": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/special/deleted/children") => (
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": { "code": "invalidRequest",
                    "message": "The special folder identifier isn't valid" } }),
            ),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        p.drive_type = Some("personal".into());
        let outcome = p.delete_permanent("/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotSupported(ref m)) if m.contains("recycle bin")),
            "{outcome:?}"
        );
        assert!(!requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("DELETE")));
        server.abort();

        for answer in [
            (|method: &Method, path: &str| match (method, path) {
                (&Method::GET, "/v1.0/me/drive/root") => (
                    StatusCode::OK,
                    serde_json::json!({ "id": "ROOT", "name": "root", "size": 0, "folder": {} }),
                ),
                (&Method::GET, "/v1.0/me/drive/special/deleted/children") => (
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": { "code": "invalidRequest", "message": "Invalid $top" } }),
                ),
                _ => (
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": { "code": "itemNotFound" } }),
                ),
            }) as fn(&Method, &str) -> (StatusCode, serde_json::Value),
            |method: &Method, path: &str| match (method, path) {
                (&Method::GET, "/v1.0/me/drive/root") => (
                    StatusCode::OK,
                    serde_json::json!({ "id": "ROOT", "name": "root", "size": 0, "folder": {} }),
                ),
                _ => (
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": { "code": "itemNotFound" } }),
                ),
            },
        ] {
            let (mut p, _requests, server) = graph_fixture(answer).await;
            p.drive_type = Some("business".into());
            let outcome = p.delete_permanent("/a.txt").await;
            assert!(matches!(outcome, Ok(false)), "{outcome:?}");
            server.abort();
        }
    }

    /// The recycle-bin lookup stopped after its page limit and returned
    /// what it had: a match on the first page was purged while pages never
    /// read could hold a second item of the name. A bin that does not end
    /// within the limit refuses the purge.
    #[tokio::test]
    async fn a_permanent_delete_refuses_a_recycle_bin_it_cannot_read_to_the_end() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::GET, "/v1.0/me/drive/root") => (
                StatusCode::OK,
                serde_json::json!({ "id": "ROOT", "name": "root", "size": 0, "folder": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/special/deleted/children") => (
                StatusCode::OK,
                serde_json::json!({
                    "value": [{ "id": "T1", "name": "a.txt", "parentReference": { "id": "ROOT" } }],
                    "@odata.nextLink": "{base}/v1.0/me/drive/special/deleted/children/more",
                }),
            ),
            // A bin that never ends: every further page is empty and links on.
            (&Method::GET, "/v1.0/me/drive/special/deleted/children/more") => (
                StatusCode::OK,
                serde_json::json!({
                    "value": [],
                    "@odata.nextLink": "{base}/v1.0/me/drive/special/deleted/children/more",
                }),
            ),
            (&Method::DELETE, _) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        let outcome = p.delete_permanent("/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("pages")),
            "{outcome:?}"
        );
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("DELETE")),
            "{:?}",
            requests.lock().unwrap()
        );
        server.abort();
    }

    /// A restore answered 503 by a gateway may have been applied behind it:
    /// it comes back applied and unconfirmed, never as a failure to send
    /// again, while Graph's own 400 stays a plain refusal.
    #[tokio::test]
    async fn a_restore_a_gateway_answered_is_applied_and_not_confirmed() {
        use axum::http::{Method, StatusCode};
        let (mut p, requests, server) = graph_fixture(|method, path| {
            let item = |id: &str, name: &str| {
                serde_json::json!({ "id": id, "name": name, "size": 5, "file": {},
                    "parentReference": { "path": "/drive/root:" } })
            };
            let versions = serde_json::json!({ "value": [
                { "id": "2.0", "size": 5, "lastModifiedDateTime": "2026-01-02T00:00:00Z" },
                { "id": "1.0", "size": 2, "lastModifiedDateTime": "2026-01-01T00:00:00Z" }
            ] });
            match (method, path) {
                (&Method::GET, "/v1.0/me/drive/root:/f.txt") => {
                    (StatusCode::OK, item("F1", "f.txt"))
                }
                (&Method::GET, "/v1.0/me/drive/root:/g.txt") => {
                    (StatusCode::OK, item("G1", "g.txt"))
                }
                (&Method::GET, "/v1.0/me/drive/items/F1/versions")
                | (&Method::GET, "/v1.0/me/drive/items/G1/versions") => (StatusCode::OK, versions),
                (&Method::POST, "/v1.0/me/drive/items/F1/versions/1.0/restoreVersion") => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({ "error": { "code": "serviceNotAvailable" } }),
                ),
                (&Method::POST, "/v1.0/me/drive/items/G1/versions/1.0/restoreVersion") => (
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": { "code": "invalidRequest" } }),
                ),
                _ => (
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": { "code": "itemNotFound" } }),
                ),
            }
        })
        .await;
        let behind_gateway = p.restore_version("/f.txt", "F1:1.0").await;
        let refused = p.restore_version("/g.txt", "G1:1.0").await;
        server.abort();
        assert!(
            matches!(&behind_gateway, Err(e) if crate::providers::was_applied(e)
                && e.to_string().contains("gateway")),
            "{behind_gateway:?}"
        );
        assert!(
            matches!(&refused, Err(e) if !crate::providers::was_applied(e)),
            "{refused:?}"
        );
        let posts = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST"))
            .count();
        assert_eq!(posts, 2, "{:?}", requests.lock().unwrap());
    }

    /// With `--onedrive-no-versions`, an upload drops the id cached for the
    /// file so that the version sweep resolves it afresh. It dropped the key
    /// with its leading slash while the cache keys have none: the id from
    /// before the upload stayed, and the sweep went to that item's versions.
    #[tokio::test]
    async fn the_no_versions_sweep_resolves_the_uploaded_file_afresh() {
        use axum::http::{Method, StatusCode};
        // The path names OTHER by the time of the sweep (a file that took
        // it): the sweep goes to NEW, the item the upload answered.
        let (mut p, requests, server) = graph_fixture(|method, path| match (method, path) {
            (&Method::PUT, "/v1.0/me/drive/root:/a.txt:/content") => {
                (StatusCode::OK, serde_json::json!({ "id": "NEW" }))
            }
            (&Method::PUT, "/v1.0/me/drive/root:/b.txt:/content") => {
                (StatusCode::OK, serde_json::json!({ "name": "b.txt" }))
            }
            (&Method::GET, "/v1.0/me/drive/root:/a.txt") => (
                StatusCode::OK,
                serde_json::json!({ "id": "OTHER", "name": "a.txt", "size": 3, "file": {} }),
            ),
            (&Method::GET, "/v1.0/me/drive/items/NEW/versions")
            | (&Method::GET, "/v1.0/me/drive/items/OTHER/versions") => {
                (StatusCode::OK, serde_json::json!({ "value": [] }))
            }
            _ => (
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": { "code": "itemNotFound" } }),
            ),
        })
        .await;
        p.set_no_versions(true);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"new").unwrap();
        p.upload(file.path().to_str().unwrap(), "/a.txt", None)
            .await
            .expect("upload");
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "PUT /v1.0/me/drive/root:/a.txt:/content",
                "PATCH /v1.0/me/drive/root:/a.txt",
                "GET /v1.0/me/drive/items/NEW/versions",
            ]
        );
        // An answer that names no item skips the sweep.
        requests.lock().unwrap().clear();
        p.upload(file.path().to_str().unwrap(), "/b.txt", None)
            .await
            .expect("upload");
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("/versions")),
            "{:?}",
            requests.lock().unwrap()
        );
        server.abort();
    }

    // Pre-existing, found by the #960 review: rename maps Graph's 409
    // nameAlreadyExists to AlreadyExists but mkdir did not, so an idempotent
    // "create if missing" (the CLI's mkdir -p and transfer paths) failed on
    // an existing folder.
    #[tokio::test]
    async fn ehud_mkdir_reports_a_taken_name_as_already_exists() {
        use axum::http::{Method, StatusCode};
        let (mut p, _requests, server) = graph_fixture(|method, path| {
            let refused = |code: &str| {
                (
                    StatusCode::CONFLICT,
                    serde_json::json!({"error":{"code":code,"message":"refused"}}),
                )
            };
            match (method, path) {
                (&Method::GET, "/v1.0/me/drive/root:/parent") => (
                    StatusCode::OK,
                    serde_json::json!({"id":"id-parent","name":"parent","size":0,"folder":{}}),
                ),
                (_, "/v1.0/me/drive/root/children") => refused("nameAlreadyExists"),
                _ => refused("resourceModified"),
            }
        })
        .await;
        assert!(
            matches!(
                p.mkdir("/taken").await,
                Err(ProviderError::AlreadyExists(ref name)) if name == "/taken"
            ),
            "a taken name is AlreadyExists"
        );
        let other = p.mkdir("/parent/child").await;
        assert!(
            other.is_err() && !matches!(other, Err(ProviderError::AlreadyExists(_))),
            "any other 409 is not: {other:?}"
        );
        server.abort();
    }

    // ─── Live check for #397 on a real account ─────────────────────────
    //
    // Run explicitly (never in CI):
    //   cargo test --release --lib live_personal_recycle_bin -- --ignored --nocapture
    // Env: ONEDRIVE_TEST_PROFILE (default "OneDrive").
    //
    // Connects the saved profile the way the CLI does, reads the drive type
    // Graph reports, then asks for the recycle bin. On a drive that exposes
    // it the listing simply succeeds; on one that does not, the answer must
    // be the declared limit and never the raw 400. Read-only: nothing is
    // written, trashed or purged.
    #[tokio::test]
    #[ignore = "live OneDrive test; run explicitly"]
    async fn live_personal_recycle_bin_is_reported_as_a_limit() {
        let profile_query =
            std::env::var("ONEDRIVE_TEST_PROFILE").unwrap_or_else(|_| "OneDrive".to_string());
        crate::credential_store::CredentialStore::init().expect("vault init failed");
        let store = crate::credential_store::CredentialStore::from_cache().expect("vault not open");
        let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)
            .expect("profile listing failed");
        let matched = profiles
            .iter()
            .find(|p| {
                p.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(&profile_query))
            })
            .cloned()
            .expect("test profile not found");
        let profile_id = matched
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let (client_id, client_secret) =
            crate::bridge_commands::resolve_oauth_client_config(&store, "onedrive");
        let mut p = OneDriveProvider::new(OneDriveConfig::new(&client_id, &client_secret))
            .with_profile_id(&profile_id);
        p.connect().await.expect("connect failed");
        eprintln!("driveType reported by Graph: {:?}", p.drive_type);
        match p.list_trash().await {
            Ok(entries) => eprintln!("recycle bin exposed: {} entries", entries.len()),
            Err(ProviderError::NotSupported(msg)) => {
                assert!(msg.contains("recycle bin"), "{msg}");
                eprintln!("LIMIT (as designed): {msg}");
            }
            Err(other) => panic!("a raw failure leaked instead of the limit: {other}"),
        }
    }

    /// The exact answer a personal drive gives `/me/drive/special/deleted`
    /// (#397, reported verbatim): recognised as the API limit it is, and the
    /// message names the account kind and where the bin still lives. Any
    /// other 400, and the same body on another status, stay ordinary errors.
    #[test]
    fn personal_recycle_bin_400_is_reported_as_a_limit_not_a_failure() {
        let body = r#"{"error":{"code":"invalidRequest","message":"The special folder identifier isn't valid","innerError":{"date":"2026-07-08T10:00:00","request-id":"r","client-request-id":"c"}}}"#;
        let bad = reqwest::StatusCode::BAD_REQUEST;

        let limit = recycle_bin_not_exposed(bad, body, Some("personal")).expect("the limit");
        assert!(matches!(limit, ProviderError::NotSupported(_)), "{limit:?}");
        let text = limit.to_string();
        assert!(text.contains("OneDrive Personal"), "{text}");
        assert!(text.contains("onedrive.live.com"), "{text}");
        assert!(
            !text.contains("invalidRequest"),
            "raw API code must not leak: {text}"
        );

        // Drive type unknown (connect could not read it): still a limit.
        let unknown = recycle_bin_not_exposed(bad, body, None).expect("the limit");
        assert!(unknown.to_string().contains("recycle bin"));

        // A business drive answering the same way is named for what it is.
        let business = recycle_bin_not_exposed(bad, body, Some("business")).expect("the limit");
        assert!(business.to_string().contains("business"), "{business}");

        // A different 400 is not this limit.
        let other = r#"{"error":{"code":"invalidRequest","message":"Invalid filter clause"}}"#;
        assert!(recycle_bin_not_exposed(bad, other, Some("personal")).is_none());
        // The same body on a 404 is not this limit either.
        assert!(
            recycle_bin_not_exposed(reqwest::StatusCode::NOT_FOUND, body, Some("personal"))
                .is_none()
        );
        // Garbage is never a limit.
        assert!(recycle_bin_not_exposed(bad, "not json", Some("personal")).is_none());
    }

    #[test]
    fn encode_path_segments_preserves_slash_but_encodes_each_segment() {
        assert_eq!(
            OneDriveProvider::encode_path_segments("foo/bar/baz"),
            "foo/bar/baz"
        );
        // spaces and special chars get percent-encoded per segment
        let encoded = OneDriveProvider::encode_path_segments("my docs/hello world.txt");
        assert_eq!(encoded, "my%20docs/hello%20world.txt");
        // plus sign is reserved in URL forms, should be encoded
        let encoded = OneDriveProvider::encode_path_segments("a+b/c&d");
        assert!(encoded.contains("%2B"));
        assert!(encoded.contains("%26"));
        // separator between segments stays unencoded
        assert!(encoded.contains('/'));
    }

    #[test]
    fn encode_path_segments_handles_empty_and_single_segment() {
        assert_eq!(OneDriveProvider::encode_path_segments(""), "");
        assert_eq!(
            OneDriveProvider::encode_path_segments("file.txt"),
            "file.txt"
        );
    }

    #[test]
    fn api_path_targets_root_when_empty() {
        let p = test_provider();
        assert_eq!(p.api_path(""), format!("{}/me/drive/root", GRAPH_API_BASE));
        assert_eq!(p.api_path("/"), format!("{}/me/drive/root", GRAPH_API_BASE));
        assert_eq!(
            p.api_path("folder"),
            format!("{}/me/drive/root:/folder", GRAPH_API_BASE)
        );
        assert_eq!(
            p.api_path("/nested/file.txt"),
            format!("{}/me/drive/root:/nested/file.txt", GRAPH_API_BASE)
        );
    }

    #[test]
    fn api_path_url_encodes_each_segment_individually() {
        let p = test_provider();
        let path = p.api_path("my docs/hello world.txt");
        assert!(path.ends_with("/me/drive/root:/my%20docs/hello%20world.txt"));
    }

    #[test]
    fn api_item_routes_root_alias_and_plain_id() {
        let p = test_provider();
        assert_eq!(
            p.api_item("root"),
            format!("{}/me/drive/root", GRAPH_API_BASE)
        );
        assert_eq!(
            p.api_item("01ABC123"),
            format!("{}/me/drive/items/01ABC123", GRAPH_API_BASE)
        );
    }

    // T-DEBT-05 S1-T02d: OneDrive rate-limit detection + marker emission.

    #[test]
    fn onedrive_is_rate_limited_recognises_429_and_503() {
        assert!(onedrive_is_rate_limited(429));
        assert!(onedrive_is_rate_limited(503));
        assert!(!onedrive_is_rate_limited(500));
        assert!(!onedrive_is_rate_limited(404));
        assert!(!onedrive_is_rate_limited(200));
    }

    #[test]
    fn onedrive_retry_marker_tail_primary_header_wins() {
        // Retry-After=15 must win over X-RateLimit-Reset; the test sets
        // reset to a 60s future delta to ensure the primary path is taken.
        let tail = onedrive_retry_marker_tail(429, Some("15"), Some("160"), 100)
            .expect("primary header path");
        assert!(tail.contains("retry-after-secs=15"));
    }

    #[test]
    fn onedrive_retry_marker_tail_falls_back_to_x_ratelimit_reset() {
        // No Retry-After header; X-RateLimit-Reset=160 with now=100 → 60s.
        let tail = onedrive_retry_marker_tail(429, None, Some("160"), 100)
            .expect("X-RateLimit-Reset fallback");
        assert!(tail.contains("retry-after-secs=60"));
    }

    #[test]
    fn onedrive_retry_marker_tail_returns_none_if_reset_in_past() {
        // X-RateLimit-Reset = 90 but now = 100: stale signal, no marker.
        assert_eq!(onedrive_retry_marker_tail(429, None, Some("90"), 100), None);
    }

    #[test]
    fn onedrive_retry_marker_tail_returns_none_when_not_rate_limited() {
        // 500 is not a throttle for OneDrive; ignore both headers.
        assert_eq!(
            onedrive_retry_marker_tail(500, Some("30"), Some("160"), 100),
            None
        );
    }

    #[test]
    fn onedrive_retry_marker_tail_returns_none_when_both_headers_missing() {
        assert_eq!(onedrive_retry_marker_tail(429, None, None, 100), None);
    }

    // ---------------------------------------------------------------------
    // S2-T03 multipart trait wiring
    // ---------------------------------------------------------------------

    #[test]
    fn onedrive_meta_roundtrip_preserves_url_total_part() {
        let meta = OneDriveMultipartMeta {
            url: "https://api.onedrive.com/rup?guid=XYZ".to_string(),
            total: 524_288_000,
            part: 10_485_760,
            modified: None,
            destination: None,
        };
        let encoded = meta.encode();
        let decoded = OneDriveMultipartMeta::decode(&encoded).expect("decode");
        assert_eq!(decoded, meta);
    }

    #[test]
    fn onedrive_meta_decode_rejects_garbage() {
        assert!(matches!(
            OneDriveMultipartMeta::decode("not json").unwrap_err(),
            ProviderError::Other(_)
        ));
    }

    #[test]
    fn onedrive_runner_part_size_returns_constant_chunk_size_for_nonzero_total() {
        // The runner uses `preferred_chunk_size` verbatim, so the helper
        // mirrors `ONEDRIVE_MULTIPART_PART_SIZE = 10 MiB = 32 × 320 KiB`
        // for any non-zero total.
        assert_eq!(onedrive_runner_part_size(0), 0);
        for &total in &[
            1u64,
            ONEDRIVE_MULTIPART_PART_SIZE - 1,
            ONEDRIVE_MULTIPART_PART_SIZE,
            ONEDRIVE_MULTIPART_PART_SIZE + 1,
            ONEDRIVE_SESSION_THRESHOLD,
            500 * 1024 * 1024,
            10 * 1024 * 1024 * 1024,
        ] {
            assert_eq!(
                onedrive_runner_part_size(total),
                ONEDRIVE_MULTIPART_PART_SIZE
            );
        }
    }

    #[test]
    fn onedrive_content_range_math_covers_500_mib_with_10mib_chunks() {
        // 500 MiB / 10 MiB chunks = 50 full parts, no tail.
        let total: u64 = 500 * 1024 * 1024;
        let part = ONEDRIVE_MULTIPART_PART_SIZE;
        let parts = total.div_ceil(part);
        assert_eq!(parts, 50);
        let mut last_end: i128 = -1;
        for pn in 1..=parts {
            let offset = (pn - 1) * part;
            let len = part.min(total - offset);
            let end = offset + len - 1;
            // Non-final parts MUST be 320 KiB-aligned per the Graph API.
            if pn < parts {
                assert_eq!(len % (320 * 1024), 0, "part {pn} not 320 KiB-aligned");
            }
            assert!(offset as i128 > last_end);
            last_end = end as i128;
        }
        assert_eq!(last_end as u64, total - 1);
    }

    // ── KE-B3 per-backend OneDrive knob tests ──────────────────────────

    /// KE-B3.1: `set_no_versions` toggles the flag; default is false so
    /// existing call sites see no behaviour change.
    #[test]
    fn set_no_versions_toggles_flag() {
        let mut p = test_provider();
        assert!(!p.no_versions);
        p.set_no_versions(true);
        assert!(p.no_versions);
        p.set_no_versions(false);
        assert!(!p.no_versions);
    }

    /// KE-B3.2: `set_list_chunk` clamps the input to `[MIN, MAX]` and
    /// `None` clears the override. `effective_list_chunk` mirrors the
    /// stored value.
    #[test]
    fn set_list_chunk_clamps_and_clears() {
        let mut p = test_provider();
        assert!(p.effective_list_chunk().is_none());

        // Above max → clamped
        p.set_list_chunk(Some(99_999));
        assert_eq!(
            p.effective_list_chunk(),
            Some(OneDriveProvider::LIST_CHUNK_MAX)
        );

        // Below min → clamped
        p.set_list_chunk(Some(0));
        assert_eq!(
            p.effective_list_chunk(),
            Some(OneDriveProvider::LIST_CHUNK_MIN)
        );

        // Mid-range passes through
        p.set_list_chunk(Some(500));
        assert_eq!(p.effective_list_chunk(), Some(500));

        // None clears
        p.set_list_chunk(None);
        assert!(p.effective_list_chunk().is_none());
    }

    /// KE-B3.3: `set_link_scope` accepts arbitrary non-empty strings and
    /// normalises whitespace-only to None. `effective_link_scope` falls
    /// back to the legacy hardcoded `anonymous`.
    #[test]
    fn set_link_scope_overrides_default_anonymous() {
        let mut p = test_provider();
        assert_eq!(p.effective_link_scope(), "anonymous");

        p.set_link_scope(Some("organization".to_string()));
        assert_eq!(p.effective_link_scope(), "organization");

        // Whitespace-only normalises to None
        p.set_link_scope(Some("   ".to_string()));
        assert_eq!(p.effective_link_scope(), "anonymous");

        // Vendor / future scope passes through (Graph rejects at request time)
        p.set_link_scope(Some("users".to_string()));
        assert_eq!(p.effective_link_scope(), "users");

        // Explicit None clears
        p.set_link_scope(None);
        assert_eq!(p.effective_link_scope(), "anonymous");
    }
}
