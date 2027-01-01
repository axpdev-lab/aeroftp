//! Google Drive Storage Provider
//!
//! Implements StorageProvider for Google Drive using the Drive API v3.
//! Uses OAuth2 for authentication.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::info;

use super::{
    oauth2::{OAuth2Manager, OAuthConfig, OAuthProvider},
    sanitize_api_error, MultipartHandle, ProviderConfig, ProviderError, ProviderType, RemoteEntry,
    ShareLinkCapabilities, ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider,
    UploadedPart,
};

/// Google Workspace MIME type → export format mapping
const WORKSPACE_EXPORT_MAP: &[(&str, &str, &str)] = &[
    (
        "application/vnd.google-apps.document",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".docx",
    ),
    (
        "application/vnd.google-apps.spreadsheet",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".xlsx",
    ),
    (
        "application/vnd.google-apps.presentation",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ".pptx",
    ),
    (
        "application/vnd.google-apps.drawing",
        "application/pdf",
        ".pdf",
    ),
    ("application/vnd.google-apps.jam", "application/pdf", ".pdf"),
];

/// Google Drive API base URL
const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_API_BASE: &str = "https://www.googleapis.com/upload/drive/v3";

/// Threshold above which legacy `upload()` switches to the resumable session
/// path; also the runner's multipart switchover point. Below this the small
/// file path (multipart/form-data) is cheaper.
const GDRIVE_RESUMABLE_THRESHOLD: u64 = 5 * 1024 * 1024;

/// Drive's recommended chunk granularity is 256 KiB. The trait-side multipart
/// runner uses this as `preferred_chunk_size`; 8 MiB stays a multiple while
/// keeping the part count small for typical files. The runner may emit a
/// slightly smaller last part — Drive accepts that as long as the closing
/// PUT covers the final byte.
const GDRIVE_MULTIPART_PART_SIZE: u64 = 8 * 1024 * 1024;

/// Opaque metadata threaded through `MultipartHandle.upload_id` for Drive
/// resumable sessions. The trait runner only sees `upload_id` as a string; we
/// embed the session URL plus the same `part_size` / `total_size` the runner
/// computes so `upload_part` can rebuild the `Content-Range` header
/// independently from caller state.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct GDriveMultipartMeta {
    url: String,
    total: u64,
    part: u64,
}

impl GDriveMultipartMeta {
    fn encode(&self) -> String {
        serde_json::to_string(self).expect("GDriveMultipartMeta is always serializable")
    }

    fn decode(s: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(s)
            .map_err(|e| ProviderError::Other(format!("Invalid Drive multipart handle: {}", e)))
    }
}

/// The runner uses `preferred_chunk_size` verbatim as the per-part byte
/// length when `transfer_optimization_hints` returns a non-zero value
/// (see `TransferGraphProfile::resolve`). Drive's resumable session
/// requires `Content-Range` chunks to be a multiple of 256 KiB except
/// the final one, which `GDRIVE_MULTIPART_PART_SIZE = 8 MiB` honours.
/// The function returns 0 for an empty file so the trait method's
/// `total_size == 0` guard rejects the call before it ever reaches
/// the runner.
fn runner_part_size(total_size: u64) -> u64 {
    if total_size == 0 {
        return 0;
    }
    GDRIVE_MULTIPART_PART_SIZE
}

const DRIVE_FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// Why a folder the benchmark removed on Drive stays in the trash.
const DRIVE_FOLDER_KEPT_IN_TRASH: &str = "Google Drive offers no conditional delete, so AeroFTP does not delete a folder from its trash: one another client restored in the meantime would go with everything in it. Empty the trash from Google Drive to free the space";

/// A Google Docs, Sheets or Slides file (or another Workspace type).
fn is_workspace_file(file: &DriveFile) -> bool {
    file.mime_type.starts_with("application/vnd.google-apps.")
}

/// A Google Docs, Sheets or Slides file has no revision Drive can send
/// (`revisions.get?alt=media` answers fileNotDownloadable): its history lives
/// in the editor. Its revisions are listed; their download and restore are
/// refused before any revision request.
fn refuse_workspace_revisions(file: &DriveFile, path: &str) -> Result<(), ProviderError> {
    if is_workspace_file(file) {
        return Err(ProviderError::NotSupported(format!(
            "{path} is a Google Docs, Sheets or Slides file: Drive keeps its versions in the \
             editor (File > Version history), open it there to restore one"
        )));
    }
    Ok(())
}

fn is_drive_folder(file: &DriveFile) -> bool {
    file.mime_type == DRIVE_FOLDER_MIME
}

/// Google Drive file metadata from API
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct DriveFile {
    id: String,
    name: String,
    mime_type: String,
    #[serde(default)]
    size: Option<String>,
    modified_time: Option<String>,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    trashed: bool,
    #[serde(default)]
    starred: bool,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    properties: Option<HashMap<String, String>>,
    /// Server-computed digests. Present for binary files; absent for
    /// native Google Workspace docs (Sheets/Docs), which have no
    /// downloadable byte stream and thus no checksum.
    #[serde(default)]
    md5_checksum: Option<String>,
    #[serde(default)]
    sha1_checksum: Option<String>,
    #[serde(default)]
    sha256_checksum: Option<String>,
}

/// Google Drive file list response
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    next_page_token: Option<String>,
    #[serde(default)]
    incomplete_search: bool,
}

impl DriveFileList {
    fn require_complete(&self) -> Result<(), ProviderError> {
        if self.incomplete_search {
            Err(ProviderError::ParseError(
                "Google Drive returned an incomplete search; absence cannot be determined".into(),
            ))
        } else {
            Ok(())
        }
    }
}

/// T-DEBT-05 S1-T02b: Drive returns 429 Too Many Requests, plus 403 with a
/// JSON body containing `rateLimitExceeded` or `userRateLimitExceeded`
/// (per-second per-user / per-project quota). Both are throttle signals
/// for which the `Retry-After` header (seconds form) is the authoritative
/// cooldown hint. Other 403 reasons (insufficient permissions, …) are NOT
/// congestion.
fn drive_is_rate_limited(status: u16, body: &str) -> bool {
    if status == 429 {
        return true;
    }
    if status == 403 {
        return body.contains("rateLimitExceeded") || body.contains("userRateLimitExceeded");
    }
    false
}

/// Compute the marker tail to append to a Drive `ProviderError` message
/// when the response was rate-limited and a usable `Retry-After` header was
/// present. Returns `None` when the response is not a throttle signal or
/// the hint is missing/unparseable. Pure-fn for test coverage; the call
/// site does the I/O.
fn drive_retry_marker_tail(status: u16, body: &str, retry_header: Option<&str>) -> Option<String> {
    if !drive_is_rate_limited(status, body) {
        return None;
    }
    let hint = super::retry_after::parse_retry_after_seconds(retry_header.unwrap_or(""))?;
    Some(crate::transfer_dag::adaptive::embed_retry_after_marker(
        hint.as_secs(),
    ))
}

/// The receipt of the multipart part Drive answered 200 or 201, which
/// closed the resumable session: `complete_multipart_upload` requires it on
/// the last part.
const DRIVE_UPLOAD_CLOSED: &str = "drive-upload-closed";

/// Bytes a resumable upload session has taken, from the `Range: bytes=0-N`
/// of its 308 answer (N + 1); none when the header is missing (Drive has
/// kept no byte yet). A range that does not start at 0, or whose end is not
/// a number, is not a count of bytes taken: refused, never read as one.
fn drive_acknowledged_bytes(headers: &reqwest::header::HeaderMap) -> Result<u64, ProviderError> {
    let Some(value) = headers.get("range") else {
        return Ok(0);
    };
    let malformed = || {
        ProviderError::TransferFailed(
            "Google Drive answered an upload range that is not bytes=0-N: upload it again"
                .to_string(),
        )
    };
    let (start, last) = value
        .to_str()
        .ok()
        .and_then(|value| value.trim().strip_prefix("bytes="))
        .and_then(|range| range.split_once('-'))
        .ok_or_else(malformed)?;
    if start.trim() != "0" {
        return Err(malformed());
    }
    last.trim()
        .parse::<u64>()
        .ok()
        .and_then(|last| last.checked_add(1))
        .ok_or_else(malformed)
}

/// The one spelling of a Drive path every key of the folder cache and of the
/// created folder ids takes: a leading `/`, repeated separators collapsed and
/// no trailing `/` except for the root. The components keep their case and
/// spaces. `mkdir /team//data/run` stored its id under that spelling while
/// the removal looked up `/team/data/run`, so the folder the run made was not
/// found by its id and stayed (CodeRabbit on #1745).
fn canonical_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    format!("/{}", parts.join("/"))
}

/// Build a `ProviderError::Other` from a Drive HTTP error response, appending
/// the Retry-After marker if the response is a throttle signal. The
/// `context_prefix` is prepended verbatim (no formatting placeholders) and
/// the standard tail `<status>: <sanitised body>` is appended.
async fn drive_error_from_response(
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
    if let Some(tail) = drive_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref()) {
        msg.push_str(&tail);
    }
    ProviderError::Other(msg)
}

/// Google Drive provider configuration
#[derive(Debug, Clone)]
pub struct GoogleDriveConfig {
    pub client_id: String,
    pub client_secret: String,
}

impl GoogleDriveConfig {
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

/// Google Drive Storage Provider
pub struct GoogleDriveProvider {
    config: GoogleDriveConfig,
    oauth_manager: OAuth2Manager,
    client: reqwest::Client,
    connected: bool,
    current_folder_id: String,
    current_path: String,
    /// Cache: path -> (folder_id, last_access_counter): LRU eviction by access counter
    folder_cache: HashMap<String, (String, u64)>,
    /// Monotonic access counter for LRU eviction
    cache_access_counter: u64,
    /// The id the create answered with for each folder this session made,
    /// by absolute path: the identity of such a folder is that id or none,
    /// never another folder found at the path later (Onda on #1745).
    created_folder_ids: HashMap<String, String>,
    /// Authenticated user email
    account_email: Option<String>,
    account_id: Option<String>,
    /// Server profile identifier owning these OAuth tokens. Empty when the
    /// caller has not bound a profile (legacy singleton key path). Issue #214.
    profile_id: String,
    /// KE-B2.3: When true, `server_copy` appends `supportsAllDrives=true`
    /// so Google's `files.copy` succeeds across Shared Drives and between
    /// My Drive and a Shared Drive. Default false preserves the legacy
    /// (My-Drive-only) copy semantics. Rclone aligns this with the broader
    /// `--drive-server-side-across-configs` knob; we expose it under the
    /// more descriptive `--drive-cross-account-copy` name.
    cross_account_copy: bool,
    /// KE-B2.4: When true, every binary download URL (the `alt=media`
    /// variant; NOT Workspace export endpoints) is augmented with
    /// `acknowledgeAbuse=true` so Google returns the file body even when
    /// it has been flagged by the abuse classifier with
    /// `cannotDownloadAbusiveFile`. Without the flag the API returns 403
    /// with that error code. Users opt in explicitly because the flag is
    /// a legal acknowledgement of the abusive content risk.
    acknowledge_abuse: bool,
    /// Scheme and host of a local API double, in tests.
    #[cfg(test)]
    api_origin_override: Option<String>,
    /// Bearer token for the double, instead of the OAuth manager's.
    #[cfg(test)]
    test_access_token: Option<String>,
}

/// Where `rename` or `replace` takes a file (see `rename_place`).
struct RenamePlace {
    file_id: String,
    /// The MIME type of the item being moved.
    mime_type: String,
    from_parent_id: String,
    to_parent_id: String,
    new_name: String,
    /// Another item that already has `new_name` in the destination folder.
    occupant: Option<DriveFile>,
}

impl GoogleDriveProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: GoogleDriveConfig) -> Self {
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
            current_folder_id: "root".to_string(),
            current_path: "/".to_string(),
            folder_cache: HashMap::new(),
            cache_access_counter: 0,
            created_folder_ids: HashMap::new(),
            account_email: None,
            account_id: None,
            profile_id: String::new(),
            cross_account_copy: false,
            acknowledge_abuse: false,
            #[cfg(test)]
            api_origin_override: None,
            #[cfg(test)]
            test_access_token: None,
        }
    }

    /// `DRIVE_API_BASE`, pointed at a local double in tests.
    fn drive_api(&self) -> String {
        #[cfg(test)]
        if let Some(origin) = &self.api_origin_override {
            return format!("{origin}/drive/v3");
        }
        DRIVE_API_BASE.to_string()
    }

    /// `UPLOAD_API_BASE`, pointed at a local double in tests.
    fn upload_api(&self) -> String {
        #[cfg(test)]
        if let Some(origin) = &self.api_origin_override {
            return format!("{origin}/upload/drive/v3");
        }
        UPLOAD_API_BASE.to_string()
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

    /// KE-B2.3: Toggle `supportsAllDrives=true` on `files.copy` so the
    /// server-side copy succeeds across Shared Drives and between My
    /// Drive and a Shared Drive.
    pub fn set_cross_account_copy(&mut self, enabled: bool) {
        self.cross_account_copy = enabled;
    }

    /// KE-B2.4: Toggle the `acknowledgeAbuse=true` query parameter on
    /// `alt=media` binary downloads. Users opt in explicitly because the
    /// flag is a legal acknowledgement of the abuse-flag risk.
    pub fn set_acknowledge_abuse(&mut self, enabled: bool) {
        self.acknowledge_abuse = enabled;
    }

    /// KE-B2.4 helper: produce the `&acknowledgeAbuse=true` suffix when
    /// the knob is active, else an empty string. Caller concatenates onto
    /// an `alt=media` URL that already has a `?` (so the leading char is
    /// always `&`).
    fn acknowledge_abuse_suffix(&self) -> &'static str {
        if self.acknowledge_abuse {
            "&acknowledgeAbuse=true"
        } else {
            ""
        }
    }

    /// Get OAuth config
    fn oauth_config(&self) -> OAuthConfig {
        OAuthConfig::google(&self.config.client_id, &self.config.client_secret)
            .with_profile_id(&self.profile_id)
    }

    /// Get authorization header
    async fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        use secrecy::ExposeSecret;
        #[cfg(test)]
        if let Some(token) = &self.test_access_token {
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
            .has_tokens(OAuthProvider::Google, &self.profile_id)
    }

    /// List files in a folder by ID
    async fn list_folder(&self, folder_id: &str) -> Result<Vec<DriveFile>, ProviderError> {
        let mut all_files = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let mut url = format!(
                "{}/files?q='{}'+in+parents+and+trashed=false&fields=files(id,name,mimeType,size,modifiedTime,parents,starred,description,properties,md5Checksum,sha1Checksum,sha256Checksum),nextPageToken,incompleteSearch&pageSize=1000",
                self.drive_api(), folder_id
            );

            if let Some(ref token) = page_token {
                url.push_str(&format!("&pageToken={}", token));
            }

            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !response.status().is_success() {
                return Err(drive_error_from_response(response, "API error").await);
            }

            let list: DriveFileList = response
                .json()
                .await
                .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;
            list.require_complete()?;

            all_files.extend(list.files);

            match list.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }

        Ok(all_files)
    }

    /// The file or folder named exactly `name` in `parent_id`. Drive's
    /// `name='x'` search ignores letter case while Drive keeps `A.txt` and
    /// `a.txt` as two items, so the search can answer the other one, alone
    /// or listed first: `a.txt` resolved to `A.txt`, and an upload of
    /// `a.txt` overwrote it. Only a hit of the exact name counts (as in
    /// rclone's Drive backend).
    async fn find_by_name(
        &self,
        name: &str,
        parent_id: &str,
    ) -> Result<Option<DriveFile>, ProviderError> {
        self.find_by_name_of(name, parent_id, false).await
    }

    /// [`Self::find_by_name`] of a folder only: Drive keeps a file and a
    /// folder of one name side by side, and a file found first would hide
    /// the folder (on its page or a later one).
    async fn find_folder_by_name(
        &self,
        name: &str,
        parent_id: &str,
    ) -> Result<Option<DriveFile>, ProviderError> {
        self.find_by_name_of(name, parent_id, true).await
    }

    async fn find_by_name_of(
        &self,
        name: &str,
        parent_id: &str,
        folders_only: bool,
    ) -> Result<Option<DriveFile>, ProviderError> {
        let escaped_name = name.replace('\\', "\\\\").replace('\'', "\\'");
        let mut query = format!(
            "name='{}' and '{}' in parents and trashed=false",
            escaped_name, parent_id
        );
        if folders_only {
            query.push_str(" and mimeType='application/vnd.google-apps.folder'");
        }

        let base_url = format!(
            "{}/files?q={}&fields=files(id,name,mimeType,size,modifiedTime,parents,md5Checksum,sha1Checksum,sha256Checksum),nextPageToken,incompleteSearch&pageSize=1000",
            self.drive_api(),
            urlencoding::encode(&query)
        );
        let mut token: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let mut url = base_url.clone();
            if let Some(token) = &token {
                url.push_str("&pageToken=");
                url.push_str(&urlencoding::encode(token));
            }
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
            if !response.status().is_success() {
                return Err(drive_error_from_response(response, "Lookup failed").await);
            }
            let page: DriveFileList = response
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
            page.require_complete()?;
            if let Some(file) = page
                .files
                .into_iter()
                .find(|file| file.name == name && (!folders_only || is_drive_folder(file)))
            {
                return Ok(Some(file));
            }
            match page.next_page_token {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => token = Some(next),
                Some(_) => {
                    return Err(ProviderError::ParseError(
                        "Google Drive lookup pagination did not advance".into(),
                    ))
                }
                None => return Ok(None),
            }
        }
    }

    /// P2-6: LRU eviction: remove least-recently-accessed half when cache exceeds max
    fn trim_cache_if_needed(&mut self) {
        const MAX_CACHE_SIZE: usize = 10_000;
        if self.folder_cache.len() > MAX_CACHE_SIZE {
            // Sort by access counter (ascending = least recently used first)
            let mut entries: Vec<(String, u64)> = self
                .folder_cache
                .iter()
                .map(|(k, (_, counter))| (k.clone(), *counter))
                .collect();
            entries.sort_by_key(|(_, counter)| *counter);
            // Remove oldest half
            let to_remove = entries.len() / 2;
            for (key, _) in entries.into_iter().take(to_remove) {
                self.folder_cache.remove(&key);
            }
        }
    }

    /// `path` as the absolute path the folder cache and the created folder
    /// ids are keyed by: a relative path is taken from the current folder,
    /// and the result is in its canonical form (see [`canonical_path`]).
    fn absolute_path(&self, path: &str) -> String {
        if path.starts_with('/') {
            canonical_path(path)
        } else {
            canonical_path(&format!(
                "{}/{path}",
                self.current_path.trim_end_matches('/')
            ))
        }
    }

    /// Drop the cached ids of the folder at `path` and of every folder under
    /// it. A rename, move or delete leaves them pointing at a folder that is
    /// no longer there: after `/a` moved to `/b`, a new `/a` still resolved to
    /// the moved folder, and deleting `/a/x` deleted `/b/x`. Under every
    /// capitalization: a folder is cached under the spelling of each lookup,
    /// so one whose case another client changed (or that the case-blind
    /// lookup found under another spelling) sat there twice, and the other
    /// spelling outlived the move. The keys keep their case: `A` and `a` are
    /// two items, and forgetting both costs one lookup.
    fn forget_folder(&mut self, path: &str) {
        let path = self.absolute_path(path);
        super::forget_cached_subtree_ignoring_case(&mut self.folder_cache, &path);
    }

    /// The id of `parent`, the folder part of a path already stripped of
    /// its slashes. An absolute path resolves from the root and a relative
    /// one from the current folder, as on every other provider. Until
    /// 2026-09-25 each call site chose for itself: most sent a one-segment
    /// path to the current folder even with a leading slash, so `mkdir("/x")`
    /// after a `cd` landed in the wrong folder; the downloads sent it to the
    /// root; and a longer relative path always went to the root.
    async fn parent_folder_id(
        &mut self,
        absolute: bool,
        parent: &str,
    ) -> Result<String, ProviderError> {
        if absolute {
            return self.resolve_path(&format!("/{parent}")).await;
        }
        if parent.is_empty() {
            return Ok(self.current_folder_id.clone());
        }
        let joined = format!("{}/{parent}", self.current_path.trim_end_matches('/'));
        self.resolve_path(&joined).await
    }

    /// Resolve path to folder ID
    async fn resolve_path(&mut self, path: &str) -> Result<String, ProviderError> {
        // Check cache (update LRU counter on hit)
        if let Some((id, counter)) = self.folder_cache.get_mut(&canonical_path(path)) {
            self.cache_access_counter += 1;
            *counter = self.cache_access_counter;
            return Ok(id.clone());
        }

        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok("root".to_string());
        }

        let mut current_id = "root".to_string();
        let mut current_path = String::new();

        for part in path.split('/') {
            if part.is_empty() {
                continue;
            }

            current_path.push('/');
            current_path.push_str(part);

            // Check cache for intermediate paths (update LRU counter on hit)
            if let Some((id, counter)) = self.folder_cache.get_mut(&current_path) {
                self.cache_access_counter += 1;
                *counter = self.cache_access_counter;
                current_id = id.clone();
                continue;
            }

            let file = self
                .find_by_name(part, &current_id)
                .await?
                .ok_or_else(|| ProviderError::NotFound(current_path.clone()))?;

            if file.mime_type != "application/vnd.google-apps.folder" {
                return Err(ProviderError::InvalidPath(format!(
                    "{} is not a folder",
                    part
                )));
            }

            current_id = file.id;
            self.trim_cache_if_needed();
            self.cache_access_counter += 1;
            self.folder_cache.insert(
                current_path.clone(),
                (current_id.clone(), self.cache_access_counter),
            );
        }

        Ok(current_id)
    }

    /// Where a rename or replace of `from` to `to` takes the file: its
    /// source and destination folders, the new name, and the other item
    /// that already has that name there, if any.
    async fn rename_place(&mut self, from: &str, to: &str) -> Result<RenamePlace, ProviderError> {
        let from_path_is_absolute = from.starts_with('/');
        let from_path = from.trim_matches('/');
        let (from_parent_path, file_name) = if let Some(pos) = from_path.rfind('/') {
            (&from_path[..pos], &from_path[pos + 1..])
        } else {
            ("", from_path)
        };
        let from_parent_id = self
            .parent_folder_id(from_path_is_absolute, from_parent_path)
            .await?;
        let file = self
            .find_by_name(file_name, &from_parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(from.to_string()))?;

        let to_path_is_absolute = to.starts_with('/');
        let to_path = to.trim_matches('/');
        let (to_parent_path, new_name) = if let Some(pos) = to_path.rfind('/') {
            (&to_path[..pos], &to_path[pos + 1..])
        } else {
            ("", to_path)
        };
        let to_parent_id = self
            .parent_folder_id(to_path_is_absolute, to_parent_path)
            .await?;
        let occupant = self
            .find_by_name(new_name, &to_parent_id)
            .await?
            .filter(|existing| existing.id != file.id);
        Ok(RenamePlace {
            file_id: file.id,
            mime_type: file.mime_type,
            from_parent_id,
            to_parent_id,
            new_name: new_name.to_string(),
            occupant,
        })
    }

    /// A folder replace: rename the folder at `to` aside, move the new one
    /// in, and only then trash the old one. If the move fails the old one
    /// gets its name back; if the trash fails the replace is done and the
    /// leftover is reported.
    async fn replace_folder_by_setting_aside(
        &mut self,
        from: &str,
        to: &str,
        place: &RenamePlace,
        occupant: &DriveFile,
    ) -> Result<(), ProviderError> {
        let aside = super::set_aside_name(&place.new_name);
        let aside_path = match to.trim_end_matches('/').rsplit_once('/') {
            Some((parent, _)) => format!("{parent}/{aside}"),
            None => aside.clone(),
        };
        self.patch_drive_file(&occupant.id, &serde_json::json!({ "name": aside }), None)
            .await?;
        if let Err(e) = self.patch_into_place(place).await {
            let restored = self
                .patch_drive_file(
                    &occupant.id,
                    &serde_json::json!({ "name": occupant.name }),
                    None,
                )
                .await;
            return Err(super::set_aside_move_failed(to, &aside_path, e, restored));
        }
        self.forget_folder(from);
        self.forget_folder(to);
        if let Err(e) = self
            .patch_drive_file(&occupant.id, &serde_json::json!({ "trashed": true }), None)
            .await
        {
            super::report_set_aside_leftover(to, &aside_path, &e);
        }
        Ok(())
    }

    /// One PATCH that gives the file its new name and, for a move, its new
    /// parent: Drive does both in the same request.
    async fn patch_into_place(&self, place: &RenamePlace) -> Result<(), ProviderError> {
        let parents = (place.from_parent_id != place.to_parent_id)
            .then_some((place.to_parent_id.as_str(), place.from_parent_id.as_str()));
        self.patch_drive_file(
            &place.file_id,
            &serde_json::json!({ "name": place.new_name }),
            parents,
        )
        .await
    }

    /// PATCH the metadata of `file_id` with `metadata`, moving it from the
    /// second folder of `parents` to the first when given.
    async fn patch_drive_file(
        &self,
        file_id: &str,
        metadata: &serde_json::Value,
        parents: Option<(&str, &str)>,
    ) -> Result<(), ProviderError> {
        let mut url = format!("{}/files/{}", self.drive_api(), file_id);
        if let Some((add, remove)) = parents {
            url = format!(
                "{}?addParents={}&removeParents={}",
                url,
                urlencoding::encode(add),
                urlencoding::encode(remove)
            );
        }
        let response = self
            .client
            .patch(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(metadata.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Rename/move failed: {}",
                sanitize_api_error(&text)
            )));
        }
        Ok(())
    }

    /// Check if MIME type is a Google Workspace type and return export MIME + extension
    fn workspace_export_info(mime_type: &str) -> Option<(&'static str, &'static str)> {
        WORKSPACE_EXPORT_MAP
            .iter()
            .find(|(ws_mime, _, _)| *ws_mime == mime_type)
            .map(|(_, export_mime, ext)| (*export_mime, *ext))
    }

    /// Download a file, auto-detecting Workspace files and exporting them
    async fn download_file_by_id(
        &self,
        file_id: &str,
        mime_type: &str,
    ) -> Result<Vec<u8>, ProviderError> {
        let url = if let Some((export_mime, _)) = Self::workspace_export_info(mime_type) {
            // Workspace file: use export endpoint
            format!(
                "{}/files/{}/export?mimeType={}",
                self.drive_api(),
                file_id,
                urlencoding::encode(export_mime)
            )
        } else {
            // Regular file: use alt=media. KE-B2.4 appends
            // `acknowledgeAbuse=true` when the user opted in via
            // --drive-acknowledge-abuse so files flagged by Google as
            // abusive still download.
            format!(
                "{}/files/{}?alt=media{}",
                self.drive_api(),
                file_id,
                self.acknowledge_abuse_suffix()
            )
        };

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(drive_error_from_response(response, "Download failed").await);
        }

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(response, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    /// List files in the trash
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let mut all_files = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let mut url = format!(
                "{}/files?q=trashed=true&fields=files(id,name,mimeType,size,modifiedTime,parents),nextPageToken,incompleteSearch&pageSize=1000",
                self.drive_api()
            );

            if let Some(ref token) = page_token {
                url.push_str(&format!("&pageToken={}", token));
            }

            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !response.status().is_success() {
                return Err(drive_error_from_response(response, "List trash error").await);
            }

            let list: DriveFileList = response
                .json()
                .await
                .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;
            list.require_complete()?;

            for file in &list.files {
                all_files.push(self.to_remote_entry(file, "/Trash"));
            }

            match list.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }

        info!("Listed {} trashed files", all_files.len());
        Ok(all_files)
    }

    /// Move a file to trash by path
    pub async fn trash_file(&mut self, path: &str) -> Result<(), ProviderError> {
        self.trash_item(path, false).await
    }

    /// [`Self::trash_file`], of a folder only when `folders_only`.
    async fn trash_item(&mut self, path: &str, folders_only: bool) -> Result<(), ProviderError> {
        let original_path = path;
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name_of(file_name, &parent_id, folders_only)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
        self.trash_id(&file.id, original_path).await
    }

    /// Move the item `id`, found at `original_path`, to the trash.
    async fn trash_id(&mut self, id: &str, original_path: &str) -> Result<(), ProviderError> {
        let path = original_path.trim_matches('/');
        let url = format!("{}/files/{}", self.drive_api(), id);
        let body = serde_json::json!({ "trashed": true });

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
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Trash failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Trashed: {}", path);
        self.forget_folder(original_path);
        Ok(())
    }

    /// Restore a file from trash by file ID
    pub async fn restore_from_trash(&mut self, file_id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/files/{}", self.drive_api(), file_id);
        let body = serde_json::json!({ "trashed": false });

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
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Restore from trash failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Restored from trash: {}", file_id);
        Ok(())
    }

    /// Star or unstar a file by path
    pub async fn set_starred(&mut self, path: &str, starred: bool) -> Result<(), ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let url = format!("{}/files/{}", self.drive_api(), file.id);
        let body = serde_json::json!({ "starred": starred });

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
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Set starred failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!(
            "{} file: {}",
            if starred { "Starred" } else { "Unstarred" },
            path
        );
        Ok(())
    }

    /// List comments on a file
    pub async fn list_comments(
        &mut self,
        path: &str,
    ) -> Result<Vec<serde_json::Value>, ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let url = format!(
            "{}/files/{}/comments?fields=comments(id,content,createdTime,author(displayName),resolved)&pageSize=100",
            self.drive_api(), file.id
        );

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
                "List comments failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Author {
            display_name: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Comment {
            id: String,
            content: Option<String>,
            created_time: Option<String>,
            author: Option<Author>,
            #[serde(default)]
            resolved: bool,
        }
        #[derive(Deserialize)]
        struct CommentList {
            comments: Vec<Comment>,
        }

        let list: CommentList = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        Ok(list.comments.iter().map(|c| serde_json::json!({
            "id": c.id,
            "message": c.content.clone().unwrap_or_default(),
            "created_at": c.created_time.clone().unwrap_or_default(),
            "author": c.author.as_ref().and_then(|a| a.display_name.clone()).unwrap_or_default(),
            "resolved": c.resolved,
        })).collect())
    }

    /// Add a comment to a file
    pub async fn add_comment(&mut self, path: &str, message: &str) -> Result<(), ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let url = format!(
            "{}/files/{}/comments?fields=id,content,createdTime",
            self.drive_api(),
            file.id
        );
        let body = serde_json::json!({ "content": message });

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
                "Add comment failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Added comment to: {}", path);
        Ok(())
    }

    /// Delete a comment by ID
    pub async fn delete_comment(
        &mut self,
        path: &str,
        comment_id: &str,
    ) -> Result<(), ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let url = format!(
            "{}/files/{}/comments/{}",
            self.drive_api(),
            file.id,
            comment_id
        );

        let response = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Delete comment failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Deleted comment {} from: {}", comment_id, path);
        Ok(())
    }

    /// Look up a file in the trash by its name in the folder `parent_id`.
    /// Returns the id of the most recently modified match, or None if that
    /// folder has no trashed item of that name. Used by `delete_permanent` to
    /// resolve the path the caller just passed to `delete()` (which trashed
    /// it). The folder matters: the search went by name alone, so with
    /// `/old/a.txt` and `/new/a.txt` both in the trash a purge of
    /// `/new/a.txt` could delete `/old/a.txt` for good (the crypt overlay
    /// gives the same names in many folders).
    async fn find_trashed_in(
        &mut self,
        name: &str,
        parent_id: &str,
    ) -> Result<Vec<String>, ProviderError> {
        // Escape single quotes per Drive query syntax (\').
        let escaped = name.replace('\\', "\\\\").replace('\'', "\\'");
        let q = format!(
            "name='{}' and '{}' in parents and trashed=true",
            escaped, parent_id
        );
        // The search ignores letter case (see `find_by_name`): a trashed
        // `A.txt` is not the `a.txt` the caller trashed, and this id is
        // deleted for good. Every hit of the exact name is returned: Drive
        // keeps several of one name in a folder, and the caller refuses to
        // choose among them. Every page is read before that: a second item
        // of the name on a page never read would make the first look like
        // the only one, and it would be purged. A search that does not end
        // within `MAX_PAGES` is refused rather than read as complete.
        const MAX_PAGES: usize = 20;
        let mut ids = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut url = format!(
                "{}/files?q={}&fields=files(id,name,mimeType),nextPageToken,incompleteSearch&pageSize=100",
                self.drive_api(),
                urlencoding::encode(&q)
            );
            if let Some(token) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(&urlencoding::encode(token));
            }
            let response = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
            if !response.status().is_success() {
                return Err(drive_error_from_response(response, "Trash search failed:").await);
            }
            let list: DriveFileList = response.json().await.map_http_err(|e| {
                ProviderError::Other(format!("Trash search parse error: {}", e))
            })?;
            list.require_complete()?;
            ids.extend(
                list.files
                    .into_iter()
                    .filter(|f| f.name == name)
                    .map(|f| f.id),
            );
            match list.next_page_token {
                Some(token) => page_token = Some(token),
                None => return Ok(ids),
            }
        }
        Err(ProviderError::ServerError(format!(
            "Not purged: the trash search for {name} did not end within {MAX_PAGES} pages, so a second item of the name cannot be ruled out"
        )))
    }

    /// The folder at `path` before a change to it, checked from the root
    /// down: every folder on the way, the last one included, must be by its
    /// own fresh metadata a live folder of that name inside the folder
    /// checked before it. The ids come from the folder cache or a lookup of
    /// the name among the folders of that parent. A cached id that fails the
    /// check (a folder another client has since moved, renamed or trashed,
    /// or one under a moved ancestor) is dropped with everything cached
    /// under it, and the path is looked up again once; a path that no longer holds such a chain of folders is
    /// `NotFound`, and nothing is changed. The id returned is the one
    /// checked and the one to change (CodeRabbit on #1745: checking only
    /// the last folder and its parent let a folder whose grandparent had
    /// moved pass).
    ///
    /// A relative path names a folder under the current folder, the one `cd`
    /// resolved: the walk must pass through that very folder at the current
    /// path, and is `NotFound` otherwise. After `cd /team`, another client
    /// moving that folder and making a new `/team` used to send the removal
    /// of `archive` to the new folder's `archive` (CodeRabbit on #1745).
    async fn verified_folder_id(&mut self, path: &str) -> Result<String, ProviderError> {
        let absolute = self.absolute_path(path);
        if absolute.trim_matches('/').is_empty() {
            return Err(ProviderError::NotFound(path.trim_matches('/').to_string()));
        }
        let anchor = match self.absolute_path("") {
            current if !path.starts_with('/') && current != "/" => {
                Some((current, self.parent_folder_id(false, "").await?))
            }
            _ => None,
        };
        for fresh in [false, true] {
            match self.verified_chain(&absolute, anchor.as_ref()).await {
                Ok(Ok(id)) => return Ok(id),
                Ok(Err(stale)) if !fresh => self.forget_folder(&stale),
                Ok(Err(_)) | Err(ProviderError::NotFound(_)) => break,
                Err(e) => return Err(e),
            }
        }
        Err(ProviderError::NotFound(path.trim_matches('/').to_string()))
    }

    /// The walk of [`Self::verified_folder_id`] over the absolute `path`:
    /// the id of its last folder when every folder on the way passes the
    /// check, otherwise the first path that failed it. With an `anchor`, the
    /// folder at its path must be its id, or the walk is `NotFound`.
    async fn verified_chain(
        &mut self,
        path: &str,
        anchor: Option<&(String, String)>,
    ) -> Result<Result<String, String>, ProviderError> {
        let mut parent_id = self.root_folder_id().await?;
        let mut prefix = String::new();
        for part in path.split('/').filter(|part| !part.is_empty()) {
            prefix.push('/');
            prefix.push_str(part);
            // An id the cache has is checked below; one it lacks is looked up
            // among the folders of the parent just checked, never by a name
            // lookup a file of the name could answer first (CodeRabbit on
            // #1745: a cold cache refused a folder a warm one removed).
            let (id, looked_up) = match self.folder_cache.get(&prefix) {
                Some((cached, _)) => (cached.clone(), false),
                None => {
                    let found = self
                        .find_folder_by_name(part, &parent_id)
                        .await?
                        .ok_or_else(|| ProviderError::NotFound(prefix.clone()))?;
                    (found.id, true)
                }
            };
            if !self.folder_is(&id, part, &parent_id).await? {
                return Ok(Err(prefix));
            }
            // Cached only once its own metadata passed: an id whose check
            // failed or did not answer is never one a later upload resolves
            // the path to (CodeRabbit on #1745).
            if looked_up {
                self.cache_folder(&prefix, &id);
            }
            if anchor.is_some_and(|(at, anchor_id)| *at == prefix && *anchor_id != id) {
                return Err(ProviderError::NotFound(prefix));
            }
            parent_id = id;
        }
        Ok(Ok(parent_id))
    }

    /// Whether the item `id` is, by its own fresh metadata, a live folder
    /// named `name` inside the folder `parent_id`.
    async fn folder_is(
        &mut self,
        id: &str,
        name: &str,
        parent_id: &str,
    ) -> Result<bool, ProviderError> {
        let url = format!(
            "{}/files/{}?fields=id,name,mimeType,parents,trashed",
            self.drive_api(),
            id
        );
        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !response.status().is_success() {
            return Err(drive_error_from_response(response, "Lookup failed").await);
        }
        let file: DriveFile = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        Ok(file.name == name
            && is_drive_folder(&file)
            && !file.trashed
            && file.parents.iter().any(|parent| parent == parent_id))
    }

    /// The real id of My Drive's root, which the `root` alias stands for.
    async fn root_folder_id(&mut self) -> Result<String, ProviderError> {
        let url = format!("{}/files/root?fields=id", self.drive_api());
        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        if !response.status().is_success() {
            return Err(drive_error_from_response(response, "Lookup failed").await);
        }
        #[derive(Deserialize)]
        struct Root {
            id: String,
        }
        let root: Root = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        Ok(root.id)
    }

    /// The folder id `rmdir` would take at `path`, `None` when there is no
    /// folder there.
    async fn live_folder_id(&mut self, path: &str) -> Result<Option<String>, ProviderError> {
        let absolute = self.absolute_path(path);
        if let Some(created) = self.created_folder_ids.get(&absolute).cloned() {
            return self.created_folder_at(&absolute, &created).await;
        }
        match self.verified_folder_id(path).await {
            Ok(id) => Ok(Some(id)),
            Err(ProviderError::NotFound(_) | ProviderError::InvalidPath(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The folder this session made at the absolute `path`, whose create
    /// answered `created`: `Some(created)` while it is, by its own fresh
    /// metadata, a live folder of that name inside the folder its parent
    /// path checks to, and `None` otherwise (an empty `created` included),
    /// even when another folder is at the path now: the identity of a folder
    /// the run made is never one it did not make.
    async fn created_folder_at(
        &mut self,
        path: &str,
        created: &str,
    ) -> Result<Option<String>, ProviderError> {
        if created.is_empty() {
            return Ok(None);
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent_id = if parent.trim_matches('/').is_empty() {
            self.root_folder_id().await?
        } else {
            match self.verified_folder_id(parent).await {
                Ok(id) => id,
                Err(ProviderError::NotFound(_) | ProviderError::InvalidPath(_)) => return Ok(None),
                Err(e) => return Err(e),
            }
        };
        if self.folder_is(created, name, &parent_id).await? {
            // Later transfers and the removal resolve the path to this id.
            self.cache_folder(path, created);
            Ok(Some(created.to_string()))
        } else {
            self.forget_folder(path);
            Ok(None)
        }
    }

    /// Record `id` as the folder at the absolute `path` in the folder cache.
    fn cache_folder(&mut self, path: &str, id: &str) {
        self.trim_cache_if_needed();
        self.cache_access_counter += 1;
        self.folder_cache.insert(
            path.to_string(),
            (id.to_string(), self.cache_access_counter),
        );
    }

    /// The purge of [`StorageProvider::delete_permanent`].
    async fn purge_trashed(&mut self, path: &str) -> Result<bool, ProviderError> {
        // After `delete()` the item lives in trash with no usable path; look
        // it up by its name in the trash, among the items of its folder,
        // and call `permanent_delete` by file id. If nothing matches the path
        // is treated as already purged (Ok(false)) rather than an error so
        // the caller can continue; so is a folder that is no longer there,
        // since nothing in the trash can then be told to be this path. Two
        // trashed files of that name in that folder are refused: neither can
        // be told to be this path either.
        let path_is_absolute = path.starts_with('/');
        let trimmed = path.trim_matches('/');
        let (parent_path, basename) = match trimmed.rfind('/') {
            Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
            None => ("", trimmed),
        };
        if basename.is_empty() {
            return Ok(false);
        }
        let parent_id = match self.parent_folder_id(path_is_absolute, parent_path).await {
            Ok(id) => id,
            Err(ProviderError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let matches = self.find_trashed_in(basename, &parent_id).await?;
        let Some(target) = super::the_one_trashed_item(path, matches)? else {
            return Ok(false);
        };
        self.permanent_delete(&target).await?;
        Ok(true)
    }

    /// Permanently delete a file by file ID (bypasses trash)
    pub async fn permanent_delete(&mut self, file_id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/files/{}", self.drive_api(), file_id);

        let response = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() && response.status().as_u16() != 404 {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Permanent delete failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Permanently deleted: {}", file_id);
        Ok(())
    }

    /// Convert DriveFile to RemoteEntry
    fn to_remote_entry(&self, file: &DriveFile, path_prefix: &str) -> RemoteEntry {
        let is_dir = file.mime_type == "application/vnd.google-apps.folder";
        let size = file.size.as_ref().and_then(|s| s.parse().ok()).unwrap_or(0);

        let path = if path_prefix == "/" {
            format!("/{}", file.name)
        } else {
            format!("{}/{}", path_prefix, file.name)
        };

        let mut metadata = HashMap::new();
        metadata.insert("id".to_string(), file.id.clone());
        metadata.insert("mimeType".to_string(), file.mime_type.clone());
        if file.starred {
            metadata.insert("starred".to_string(), "true".to_string());
        }
        if let Some(ref desc) = file.description {
            metadata.insert("description".to_string(), desc.clone());
        }
        if let Some(ref props) = file.properties {
            for (k, v) in props {
                metadata.insert(format!("prop:{}", k), v.clone());
            }
        }
        if let Some((export_mime, ext)) = Self::workspace_export_info(&file.mime_type) {
            metadata.insert("exportMimeType".to_string(), export_mime.to_string());
            metadata.insert("exportExtension".to_string(), ext.to_string());
            metadata.insert("isWorkspaceFile".to_string(), "true".to_string());
        }
        // Server-computed digests (binary files only; absent for native
        // Workspace docs). Surfaced via supports_checksum()/checksum().
        if let Some(ref v) = file.md5_checksum {
            metadata.insert("md5".to_string(), v.to_ascii_lowercase());
        }
        if let Some(ref v) = file.sha1_checksum {
            metadata.insert("sha1".to_string(), v.to_ascii_lowercase());
        }
        if let Some(ref v) = file.sha256_checksum {
            metadata.insert("sha256".to_string(), v.to_ascii_lowercase());
        }

        RemoteEntry {
            name: file.name.clone(),
            path,
            is_dir,
            size,
            modified: file.modified_time.clone(),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: Some(file.mime_type.clone()),
            metadata,
        }
    }

    /// Resolve `remote_path` to (parent_id, file_name, optional pre-existing
    /// file id) and open a Drive resumable upload session. Returns the
    /// session URI from the `Location` header — the URI itself is the
    /// session identity for subsequent PUTs and the DELETE-to-abort call.
    ///
    /// Shared between `upload_part`'s multipart trait wiring
    /// (`begin_multipart_upload`) and any future caller that wants the
    /// resumable handle without the full legacy `upload()` loop. Kept
    /// separate from `upload()` for now so the legacy path stays
    /// byte-identical with what was shipped pre-v4.0.0.
    async fn open_resumable_session(
        &mut self,
        remote_path: &str,
        total_size: u64,
        content_type: Option<&str>,
        local_source_path: Option<&str>,
    ) -> Result<String, ProviderError> {
        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let existing_file_id = self
            .find_by_name(file_name, &parent_id)
            .await?
            .filter(|f| f.mime_type != "application/vnd.google-apps.folder")
            .map(|f| f.id);

        let mut metadata = if existing_file_id.is_some() {
            serde_json::json!({ "name": file_name })
        } else {
            serde_json::json!({
                "name": file_name,
                "parents": [parent_id]
            })
        };
        if let Some(date) = local_source_path.and_then(super::local_modified_rfc3339) {
            metadata["modifiedTime"] = serde_json::json!(date);
        }

        let init_url = if let Some(ref fid) = existing_file_id {
            format!("{}/files/{}?uploadType=resumable", self.upload_api(), fid)
        } else {
            format!("{}/files?uploadType=resumable", self.upload_api())
        };

        let init_request = if existing_file_id.is_some() {
            self.client.patch(&init_url)
        } else {
            self.client.post(&init_url)
        };

        let mut req = init_request
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json; charset=UTF-8")
            .header("X-Upload-Content-Length", total_size.to_string());
        if let Some(ct) = content_type {
            req = req.header("X-Upload-Content-Type", ct);
        }

        let init_response = req
            .body(metadata.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !init_response.status().is_success() {
            let status = init_response.status().as_u16();
            let text = init_response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Resumable init failed (HTTP {}): {}",
                status,
                sanitize_api_error(&text)
            )));
        }

        let session_uri = init_response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ProviderError::Other("No upload session URI returned".to_string()))?
            .to_string();
        Ok(session_uri)
    }

    /// The revisions of `file` in dialog order (its head first), every page.
    async fn revisions_of(
        &mut self,
        file: &DriveFile,
    ) -> Result<Vec<super::FileVersion>, ProviderError> {
        // Every page: Drive answers at most `pageSize` revisions per call
        // (200 when it is not set), with a `nextPageToken` while more remain.
        let mut versions = Vec::new();
        let mut token: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut budget = super::VersionListingBudget::default();
        loop {
            let mut url = format!(
                "{}/files/{}/revisions?fields=nextPageToken,revisions(id,modifiedTime,size,lastModifyingUser)&pageSize=1000",
                self.drive_api(),
                file.id
            );
            if let Some(ref token) = token {
                url.push_str("&pageToken=");
                url.push_str(&urlencoding::encode(token));
            }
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
                    "List revisions failed: {}",
                    sanitize_api_error(&text)
                )));
            }
            let body = super::version_listing_text(response).await?;
            budget.count(body.len(), &file.name)?;
            let (page, next) = revision_page(&body)?;
            versions.extend(page);
            match next {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    // A new token on every page never repeats: the page count
                    // ends the listing.
                    if seen.len() >= super::VERSION_LISTING_MAX_PAGES {
                        return Err(super::version_listing_too_long(&file.name));
                    }
                    token = Some(next)
                }
                Some(_) => {
                    return Err(ProviderError::ParseError(
                        "Google Drive revisions pagination did not advance".into(),
                    ))
                }
                None => break,
            }
        }
        // The head revision is the current contents (Drive lists it among
        // the others, oldest first). It is read after the list, so a file
        // uploaded in between has a head the list does not hold: its size
        // and time come with it, for that row.
        let head = match self.head_revision(&file.id).await? {
            // Drive gives a head revision id to files with binary content
            // only: a Docs, Sheets or Slides file lists its revisions in
            // order, the last one its current contents.
            None if is_workspace_file(file) => versions
                .iter()
                .max_by_key(|v| super::version_time_millis(v.modified.as_deref()))
                .cloned(),
            head => head,
        };
        revisions_in_dialog_order(versions, head)
    }

    /// The file whose revisions `path` addresses.
    async fn revision_file(&mut self, path: &str) -> Result<DriveFile, ProviderError> {
        let file_path_is_absolute = path.starts_with('/');
        let file_path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = file_path.rfind('/') {
            (&file_path[..pos], &file_path[pos + 1..])
        } else {
            ("", file_path)
        };
        let parent_id = self
            .parent_folder_id(file_path_is_absolute, parent_path)
            .await?;
        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
        refuse_workspace_revisions(&file, path)?;
        Ok(file)
    }

    /// The head revision of file `file_id` (its current contents) as the
    /// file's own metadata describes it; none for a file with no revision.
    async fn head_revision(
        &mut self,
        file_id: &str,
    ) -> Result<Option<super::FileVersion>, ProviderError> {
        let head_url = format!(
            "{}/files/{}?fields=headRevisionId,modifiedTime,size",
            self.drive_api(),
            file_id
        );
        let head = self
            .client
            .get(&head_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        if !head.status().is_success() {
            let text = super::version_listing_text(head).await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Reading the head revision failed: {}",
                sanitize_api_error(&text)
            )));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Head {
            head_revision_id: Option<String>,
            modified_time: Option<String>,
            size: Option<String>,
        }
        let head: Head =
            serde_json::from_str(&super::version_listing_text(head).await?).map_err(|e| {
                ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
            })?;
        Ok(head.head_revision_id.map(|id| super::FileVersion {
            id,
            modified: head.modified_time,
            size: head
                .size
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            modified_by: None,
            deleted: false,
        }))
    }

    /// The answer to a media GET of revision `version_id` of file `file_id`,
    /// refused unless it is a success.
    async fn revision_response(
        &mut self,
        file_id: &str,
        version_id: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        // KE-B2.4: revision download also honours --drive-acknowledge-abuse
        // because Google flags the underlying file, not a specific version.
        let url = format!(
            "{}/files/{}/revisions/{}?alt=media{}",
            self.drive_api(),
            file_id,
            version_id,
            self.acknowledge_abuse_suffix()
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
                "Download revision failed: {}",
                sanitize_api_error(&text)
            )));
        }
        super::require_whole_version_body(&response, "Download revision failed")?;
        Ok(response)
    }

    /// Stream a revision `response` into `out`, never held whole in memory;
    /// an answer shorter than its Content-Length is refused.
    async fn write_revision<W: tokio::io::AsyncWrite + Unpin>(
        response: reqwest::Response,
        out: &mut W,
    ) -> Result<(), ProviderError> {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        let expected = response.content_length();
        let mut stream = response.bytes_stream();
        let mut written: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            out.write_all(&chunk)
                .await
                .map_err(ProviderError::IoError)?;
            written += chunk.len() as u64;
        }
        out.flush().await.map_err(ProviderError::IoError)?;
        if let Some(expected) = expected.filter(|expected| *expected != written) {
            return Err(ProviderError::TransferFailed(format!(
                "Revision download cut short: received {written} of {expected} bytes"
            )));
        }
        Ok(())
    }

    /// Upload `local_path` to `remote_path`: a new revision of `into` when
    /// given (a file id resolved once by the caller, as a restore does, so a
    /// file put at the path meanwhile is left alone), else of the file the
    /// path names, else a new file. Answers the head revision the upload
    /// made, when Drive's answer to it names one ([`drive_made_head`]).
    async fn upload_into(
        &mut self,
        local_path: &str,
        remote_path: &str,
        into: Option<String>,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<Option<String>, ProviderError> {
        let total_size = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Read error: {}", e)))?
            .len();

        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        // A restore names the file by id: its name is not sent, so a rename
        // made by another client meanwhile stays.
        let keeps_name = into.is_some();
        let (parent_id, existing_file_id) = match into {
            // Parents are sent only for a new file.
            Some(file_id) => (String::new(), Some(file_id)),
            None => {
                let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;
                // Check if file already exists in target folder: update instead of creating duplicate
                let existing_file_id = self
                    .find_by_name(file_name, &parent_id)
                    .await?
                    .filter(|f| f.mime_type != "application/vnd.google-apps.folder")
                    .map(|f| f.id);
                (parent_id, existing_file_id)
            }
        };

        const RESUMABLE_THRESHOLD: u64 = 5 * 1024 * 1024; // 5MB
        let mut made: Option<String> = None;

        if total_size > RESUMABLE_THRESHOLD {
            // Resumable upload for large files: stream from file handle.
            // Checked before the session opens, so a refusal leaves none behind.
            let source = super::upload_source::UploadSource::observe(local_path).await?;
            source.ensure_size(total_size, "Google Drive upload")?;
            let mut metadata = if keeps_name {
                serde_json::json!({})
            } else if existing_file_id.is_some() {
                // Update: only send name, no parents (already in correct folder)
                serde_json::json!({ "name": file_name })
            } else {
                serde_json::json!({
                    "name": file_name,
                    "parents": [parent_id]
                })
            };
            if let Some(date) = super::local_modified_rfc3339(local_path) {
                metadata["modifiedTime"] = serde_json::json!(date);
            }

            // Step 1: Initiate resumable upload session
            let init_url = if let Some(ref fid) = existing_file_id {
                format!(
                    "{}/files/{}?uploadType=resumable&{DRIVE_MADE_HEAD_FIELDS}",
                    self.upload_api(),
                    fid
                )
            } else {
                format!(
                    "{}/files?uploadType=resumable&{DRIVE_MADE_HEAD_FIELDS}",
                    self.upload_api()
                )
            };

            let init_request = if existing_file_id.is_some() {
                self.client.patch(&init_url)
            } else {
                self.client.post(&init_url)
            };

            let init_response = init_request
                .header(AUTHORIZATION, self.auth_header().await?)
                .header(CONTENT_TYPE, "application/json; charset=UTF-8")
                .header("X-Upload-Content-Length", total_size.to_string())
                .body(metadata.to_string())
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !init_response.status().is_success() {
                let text = init_response.text().await.unwrap_or_default();
                return Err(ProviderError::Other(format!(
                    "Resumable init failed: {}",
                    sanitize_api_error(&text)
                )));
            }

            let session_uri = init_response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| ProviderError::Other("No upload session URI returned".to_string()))?
                .to_string();

            // Step 2: Upload in 10MB chunks from file handle
            const CHUNK_SIZE: usize = 10 * 1024 * 1024;
            let mut file = tokio::fs::File::open(local_path)
                .await
                .map_err(|e| ProviderError::Other(format!("Open file error: {}", e)))?;
            let mut offset: u64 = 0;
            // Chunks in a row Drive answered without taking a byte.
            let mut stalled = 0u32;

            while offset < total_size {
                use tokio::io::AsyncReadExt;
                let remaining = (total_size - offset) as usize;
                let this_chunk = std::cmp::min(CHUNK_SIZE, remaining);
                let mut chunk = vec![0u8; this_chunk];
                file.read_exact(&mut chunk)
                    .await
                    .map_err(|e| ProviderError::Other(format!("Read chunk error: {}", e)))?;

                let end = offset + this_chunk as u64;
                // The last chunk publishes the file: refuse a mixture of two versions.
                if end == total_size {
                    if let Err(error) = source.ensure_unchanged("Google Drive upload").await {
                        let _ = self.client.delete(&session_uri).send().await;
                        return Err(error);
                    }
                }
                let range = format!("bytes {}-{}/{}", offset, end - 1, total_size);

                let chunk_response = self
                    .client
                    .put(&session_uri)
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .header("Content-Range", &range)
                    .body(chunk)
                    .send()
                    .await
                    // The session URL carries the upload id: never in an error.
                    .map_http_err(|e| {
                        ProviderError::ConnectionFailed(e.without_url().to_string())
                    })?;

                let status = chunk_response.status().as_u16();
                if status != 200 && status != 201 && status != 308 {
                    let text = chunk_response.text().await.unwrap_or_default();
                    return Err(ProviderError::Other(format!(
                        "Chunk upload failed: {}",
                        sanitize_api_error(&text)
                    )));
                }
                // 308 is "incomplete": it names the bytes Drive holds. Fewer
                // than were sent is a short acknowledgement: the next chunk
                // starts at the first byte it lacks, with a bound on chunks
                // that take nothing. A 308 to a whole last chunk, or a count
                // outside the chunk sent, ends the session; the last chunk
                // must be answered 200 or 201.
                if status == 308 {
                    let taken = match drive_acknowledged_bytes(chunk_response.headers()) {
                        Ok(taken) => taken,
                        Err(error) => {
                            let _ = self.client.delete(&session_uri).send().await;
                            return Err(error);
                        }
                    };
                    let short = taken >= offset && taken < end;
                    if short && taken == offset {
                        stalled += 1;
                    } else {
                        stalled = 0;
                    }
                    if !(short || taken == end)
                        || (taken == end && end == total_size)
                        || stalled > 3
                    {
                        let _ = self.client.delete(&session_uri).send().await;
                        return Err(ProviderError::TransferFailed(format!(
                            "Google Drive took {taken} of {end} bytes sent and did not \
                             complete the upload: upload it again"
                        )));
                    }
                    if short {
                        use tokio::io::AsyncSeekExt;
                        file.seek(std::io::SeekFrom::Start(taken))
                            .await
                            .map_err(|e| ProviderError::Other(format!("Seek error: {}", e)))?;
                        offset = taken;
                        continue;
                    }
                } else if end < total_size {
                    // A session answered complete before its last byte was
                    // sent holds a file shorter than the one uploaded.
                    let _ = self.client.delete(&session_uri).send().await;
                    return Err(ProviderError::TransferFailed(format!(
                        "Google Drive answered the upload complete after {end} of \
                         {total_size} bytes: upload it again"
                    )));
                } else {
                    made = drive_made_head(chunk_response).await;
                }

                offset = end;
                if let Some(ref cb) = on_progress {
                    cb(offset, total_size);
                }
            }
        } else {
            // Simple multipart upload for files up to 5 MB: the metadata part,
            // then the file streamed from disk. The file reports its bytes as
            // they go out; 100 percent waits for Drive's answer (see
            // `UploadProgress`).
            let progress = super::upload_progress::UploadProgress::new(on_progress, total_size);
            progress.start();
            let file = tokio::fs::File::open(local_path)
                .await
                .map_err(|e| ProviderError::Other(format!("Read error: {}", e)))?;

            let mut metadata = if keeps_name {
                serde_json::json!({})
            } else if existing_file_id.is_some() {
                serde_json::json!({ "name": file_name })
            } else {
                serde_json::json!({
                    "name": file_name,
                    "parents": [parent_id]
                })
            };
            if let Some(date) = super::local_modified_rfc3339(local_path) {
                metadata["modifiedTime"] = serde_json::json!(date);
            }

            let boundary = "aeroftp_boundary";
            let mut head = Vec::new();
            head.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
            head.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
            head.extend_from_slice(metadata.to_string().as_bytes());
            head.extend_from_slice(b"\r\n");
            head.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
            head.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
            let tail = format!("\r\n--{}--", boundary).into_bytes();
            let body_len = head.len() as u64 + total_size + tail.len() as u64;
            use futures_util::StreamExt;
            let body = reqwest::Body::wrap_stream(
                futures_util::stream::once(async move {
                    Ok::<_, std::io::Error>(bytes::Bytes::from(head))
                })
                .chain(progress.file_stream(file))
                .chain(futures_util::stream::once(async move {
                    Ok::<_, std::io::Error>(bytes::Bytes::from(tail))
                })),
            );

            let url = if let Some(ref fid) = existing_file_id {
                format!(
                    "{}/files/{}?uploadType=multipart&{DRIVE_MADE_HEAD_FIELDS}",
                    self.upload_api(),
                    fid
                )
            } else {
                format!(
                    "{}/files?uploadType=multipart&{DRIVE_MADE_HEAD_FIELDS}",
                    self.upload_api()
                )
            };

            let request = if existing_file_id.is_some() {
                self.client.patch(&url)
            } else {
                self.client.post(&url)
            };

            let response = request
                .header(AUTHORIZATION, self.auth_header().await?)
                .header(
                    CONTENT_TYPE,
                    format!("multipart/related; boundary={}", boundary),
                )
                // A streamed body under an explicit length goes out unchunked,
                // as the buffer it replaces did.
                .header(reqwest::header::CONTENT_LENGTH, body_len)
                .body(body)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !response.status().is_success() {
                let text = response.text().await.unwrap_or_default();
                return Err(ProviderError::Other(format!(
                    "Upload failed: {}",
                    sanitize_api_error(&text)
                )));
            }

            made = drive_made_head(response).await;
            progress.complete();
        }

        info!("Uploaded {} to {}", local_path, remote_path);
        Ok(made)
    }
}

/// The fields an upload asks Drive to answer with: the head revision it made
/// ([`drive_made_head`]).
const DRIVE_MADE_HEAD_FIELDS: &str = "fields=id,headRevisionId";

/// The head revision an upload made, from Drive's answer to its last request
/// (asked with [`DRIVE_MADE_HEAD_FIELDS`]); `None` when the answer does not
/// name it.
async fn drive_made_head(response: reqwest::Response) -> Option<String> {
    let body = super::version_listing_text(response).await.ok()?;
    serde_json::from_str::<serde_json::Value>(&body)
        .ok()?
        .get("headRevisionId")?
        .as_str()
        .map(str::to_string)
}

impl GoogleDriveProvider {
    #[cfg(test)]
    pub(crate) fn set_connected_account_for_test(&mut self, permission_id: Option<&str>) {
        self.connected = true;
        self.account_email = Some("shared@example.test".into());
        self.account_id = permission_id.map(str::to_string);
    }

    fn apply_account_response(&mut self, body: &serde_json::Value) {
        if let Some(email) = body["user"]["emailAddress"].as_str() {
            self.account_email = Some(email.to_string());
        }
        self.account_id = body["user"]["permissionId"].as_str().map(str::to_string);
    }

    fn resume_account(&self) -> Option<String> {
        self.sync_namespace_identity()
            .or_else(|| self.account_email.clone())
    }
}

#[async_trait]
impl StorageProvider for GoogleDriveProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        self.oauth_manager
            .sync_owner_identity(&self.oauth_config())
            .map(Some)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::GoogleDrive
    }

    fn display_name(&self) -> String {
        "Google Drive".to_string()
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
            .then(|| serde_json::json!(["googledrive", account_id]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        if !self.is_authenticated() {
            return Err(ProviderError::AuthenticationFailed(
                "Not authenticated. Call start_auth() first.".to_string(),
            ));
        }

        // Validate token by making a simple API call
        let _ = self.list_folder("root").await?;

        self.connected = true;
        self.current_folder_id = "root".to_string();
        self.current_path = "/".to_string();

        // Fetch user email from Google Drive about endpoint
        if let Ok(auth) = self.auth_header().await {
            if let Ok(resp) = self
                .client
                .get("https://www.googleapis.com/drive/v3/about?fields=user")
                .header(AUTHORIZATION, auth)
                .send()
                .await
            {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    self.apply_account_response(&body);
                }
            }
        }

        info!("Connected to Google Drive");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.folder_cache.clear();
        self.account_id = None;
        self.account_email = None;
        info!("Disconnected from Google Drive");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let folder_id = if path == "." || path.is_empty() {
            self.current_folder_id.clone()
        } else {
            self.parent_folder_id(path.starts_with('/'), path.trim_matches('/'))
                .await?
        };

        let files = self.list_folder(&folder_id).await?;

        let path_prefix = if path == "." {
            &self.current_path
        } else {
            path
        };

        Ok(files
            .iter()
            .map(|f| self.to_remote_entry(f, path_prefix))
            .collect())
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
            format!("/{}", parts.join("/"))
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };

        let folder_id = self.resolve_path(&new_path).await?;

        self.current_folder_id = folder_id;
        self.current_path = if new_path.is_empty() {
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
        use futures_util::StreamExt;

        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;

        // For Workspace files, append the export extension to the local path
        let actual_local_path = if let Some((_, ext)) = Self::workspace_export_info(&file.mime_type)
        {
            if !local_path.ends_with(ext) {
                format!("{}{}", local_path, ext)
            } else {
                local_path.to_string()
            }
        } else {
            local_path.to_string()
        };

        let url = if let Some((export_mime, _)) = Self::workspace_export_info(&file.mime_type) {
            format!(
                "{}/files/{}/export?mimeType={}",
                self.drive_api(),
                file.id,
                urlencoding::encode(export_mime)
            )
        } else {
            // KE-B2.4: append acknowledgeAbuse when opted in.
            format!(
                "{}/files/{}?alt=media{}",
                self.drive_api(),
                file.id,
                self.acknowledge_abuse_suffix()
            )
        };

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(drive_error_from_response(response, "Download failed").await);
        }

        let mut stream = response.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(&actual_local_path)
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

        info!("Downloaded {} to {}", remote_path, actual_local_path);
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
        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;

        // Skip resume for Workspace files (exports are generated on-the-fly)
        if Self::workspace_export_info(&file.mime_type).is_some() {
            return self.download(remote_path, local_path, on_progress).await;
        }

        // KE-B2.4: append acknowledgeAbuse when opted in.
        let url = format!(
            "{}/files/{}?alt=media{}",
            self.drive_api(),
            file.id,
            self.acknowledge_abuse_suffix()
        );
        let auth = self.auth_header().await?;
        let account = self.resume_account();

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "googledrive",
                &self.drive_api(),
                &super::atomic_write::ResumeSource::account(&self.profile_id, account.as_deref()),
                &file.id,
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
        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;

        self.download_file_by_id(&file.id, &file.mime_type).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.upload_into(local_path, remote_path, None, on_progress)
            .await
            .map(|_| ())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, folder_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        // Google Drive permits duplicate-named siblings, so a plain create makes a
        // second folder of the same name every time. That broke the benchmark base
        // dir (a new `aeroftp-bench` per run, never cleaned up) and the callers
        // that rely on the AlreadyExists contract (#368). Make mkdir idempotent:
        // if the folder already exists under this parent, report AlreadyExists.
        // Only a lookup that answered lets the create go ahead: a failed one
        // (timeout, 429, 5xx) cannot rule the folder out, and creating anyway
        // makes the duplicate this check exists to prevent. The error carries
        // its status and Retry-After, so the caller's retry policy decides.
        // The name exactly: Drive keeps `photos` beside `Photos` as two
        // folders, so `mkdir /photos` there creates it.
        if self
            .find_folder_by_name(folder_name, &parent_id)
            .await?
            .is_some()
        {
            return Err(ProviderError::AlreadyExists(path.to_string()));
        }

        let metadata = serde_json::json!({
            "name": folder_name,
            "mimeType": "application/vnd.google-apps.folder",
            "parents": [parent_id]
        });

        let url = format!("{}/files", self.drive_api());

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(metadata.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "mkdir failed: {}",
                sanitize_api_error(&text)
            )));
        }

        // The folder made is the one the create names: keep its id, so the
        // identity read next is checked against it instead of being looked
        // up again by name, which takes requests another client could fill
        // with a folder of its own. An answer without an id leaves nothing
        // to check against: the folder made then has no identity.
        let absolute = if path_is_absolute {
            canonical_path(path)
        } else {
            self.absolute_path(path)
        };
        let created = response
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|body| {
                body.get("id")
                    .and_then(|id| id.as_str())
                    .map(str::to_string)
            });
        // The id is not yet the one later requests resolve the path to: the
        // folder may be moved before it is used, and a write for the path
        // would then follow it. Its identity check (`created_folder_at`)
        // caches it once its own metadata shows it at the path, so an upload
        // into the folder or its removal goes to the folder made, not to
        // another of the name another client adds (CodeRabbit and Onda on
        // #1745).
        self.forget_folder(&absolute);
        self.created_folder_ids
            .insert(absolute, created.unwrap_or_default());

        info!("Created folder: {}", path);
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        // Soft-delete: move to trash (recoverable via Trash Manager).
        // Permanent deletion only happens from the Trash Manager UI.
        self.trash_file(path).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        //
        // The folder is resolved once, and that one id is the folder listed
        // empty, the folder trashed and the identity the purge takes
        // (`live_folder_id` resolves it the same way): Drive keeps a file and
        // folders of one name side by side, and a fresh lookup by name could
        // pick another of them (CodeRabbit on #1745).
        self.rmdir_with_identity(path, false, None).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // Google Drive trashes a folder with its contents. The folder is the
        // one `verified_folder_id` checked, never a file of its name beside
        // it, and the id is the identity `capture_dir_trash_identities`
        // returned, which the purge then takes (CodeRabbit on #1745).
        self.rmdir_with_identity(path, true, None).await
    }

    /// The folder `verified_folder_id` checks at `path` is the one listed
    /// (when not `recursive`) and the one trashed, by its id; with an
    /// `identity`, only while that id is the identity, so a folder another
    /// client put at the path after the capture is never touched (CodeRabbit
    /// on #1745).
    async fn rmdir_with_identity(
        &mut self,
        path: &str,
        recursive: bool,
        identity: Option<&str>,
    ) -> Result<(), ProviderError> {
        let id = self.verified_folder_id(path).await?;
        if identity.is_some_and(|identity| identity != id) {
            return Err(ProviderError::NotFound(path.trim_matches('/').to_string()));
        }
        if !recursive {
            let children = self.list_folder(&id).await?;
            if !children.is_empty() {
                return Err(super::directory_not_empty(path, children.len()));
            }
        }
        // Accepted race: Drive has no conditional update, so an ancestor
        // another client moves between the last check above and this PATCH
        // still has the folder trashed from its new place. That is a trash,
        // which can be restored, and the purge stays bound to this id.
        self.trash_id(&id, path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.purge_trashed(path).await
    }

    fn records_dir_identities(&self) -> bool {
        true
    }

    /// The id of the live folder at each path, read before `rmdir` trashes
    /// it; `None` where no folder of that name is there.
    async fn capture_dir_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        let mut identities = Vec::with_capacity(paths.len());
        for path in paths {
            identities.push(self.live_folder_id(path).await);
        }
        identities
    }

    /// A removed folder stays in the trash: Drive's delete takes no
    /// precondition, so a folder another client restored between any check
    /// and the delete would be deleted live, with everything in it
    /// (CodeRabbit and Onda on #1745). The benchmark says where it is.
    async fn delete_permanent_dir_with_identity(
        &mut self,
        _path: &str,
        _identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        Err(ProviderError::NotSupported(
            DRIVE_FOLDER_KEPT_IN_TRASH.to_string(),
        ))
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let place = self.rename_place(from, to).await?;
        // The trait promises no overwrite, and Drive keeps two files with one
        // name side by side: a move onto an existing name left both (found
        // live on 2026-09-25). The source itself is no conflict, which is
        // what a rename that only changes the letter case finds. Drive has
        // no conditional update, so a file given that name between this
        // look and the PATCH still ends up beside it.
        if place.occupant.is_some() {
            return Err(ProviderError::AlreadyExists(to.to_string()));
        }
        self.patch_into_place(&place).await?;
        self.forget_folder(from);
        self.forget_folder(to);
        info!("Renamed {} to {}", from, to);
        Ok(())
    }

    /// A file onto a file: the new content becomes a new revision of the
    /// file at `to` (an upload by its id, the way `upload` updates an existing
    /// file), then the staged source goes to the trash. The name is never
    /// empty and never doubled, so this is the atomic replace the edit and
    /// marker paths ask for. Drive has no server-side "copy this content into
    /// that file", so the bytes pass through a local temporary file.
    ///
    /// A folder onto a folder has no content to swap: the one at `to` is
    /// renamed aside, the new one moved in, and only then is the old one
    /// trashed; if the move fails it gets its name back. Across types it is
    /// refused, and a Google Workspace document, whose content is an export,
    /// cannot be replaced this way either.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let place = self.rename_place(from, to).await?;
        let Some(occupant) = place.occupant.clone() else {
            return self.rename(from, to).await;
        };
        let source_is_dir = place.mime_type == DRIVE_FOLDER_MIME;
        super::refuse_replace_across_types(to, source_is_dir, is_drive_folder(&occupant))?;
        if source_is_dir {
            return self
                .replace_folder_by_setting_aside(from, to, &place, &occupant)
                .await;
        }
        // Folders are out by now, so any other Google type is a Workspace
        // document (or a shortcut, form or site), not stored bytes.
        let google_type = |mime: &str| mime.starts_with("application/vnd.google-apps.");
        if google_type(&place.mime_type) || google_type(&occupant.mime_type) {
            return Err(ProviderError::NotSupported(format!(
                "cannot replace {to} with {from}: a Google Workspace document has no content \
                 of its own to put in place of another file's"
            )));
        }
        let staged =
            crate::util::scratch::PrivateTemp::new("object").map_err(ProviderError::IoError)?;
        let staged_path = staged.path().to_string_lossy().to_string();
        self.download(from, &staged_path, None).await?;
        // `upload` finds the file at `to` by name and sends the content as a
        // new revision of it, by id.
        self.upload(&staged_path, to, None).await?;
        if let Err(e) = self
            .patch_drive_file(
                &place.file_id,
                &serde_json::json!({ "trashed": true }),
                None,
            )
            .await
        {
            tracing::warn!(
                "replaced the content of {to}, but trashing the staged {from} failed: {e}; \
                 delete it by hand"
            );
        }
        self.forget_folder(from);
        Ok(())
    }

    /// Yes for files: a replace uploads the new content as a revision of the
    /// file already there, in one request. A folder replace sets the old
    /// folder aside first, so it is not atomic; the callers that ask this
    /// (CLI `edit`, MCP `remote_edit`, the crypt marker paths) only ever
    /// replace a file.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(true)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if path.starts_with('/') && path.trim_matches('/').is_empty() {
            if !self.connected {
                return Err(ProviderError::NotConnected);
            }
            // The virtual root is not a child named "" in its own listing.
            // Verify the listing so authentication/server failures stay errors.
            self.list("/").await?;
            return Ok(RemoteEntry::directory("/".to_string(), "/".to_string()));
        }
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        Ok(self.to_remote_entry(&file, parent_path))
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

    /// Server-computed md5/sha1/sha256 from the Drive file metadata
    /// (one files.get call, no content download). Empty for native
    /// Google Workspace docs, which have no byte stream and thus no
    /// checksum: honest absence.
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut out = HashMap::new();
        for algo in ["md5", "sha1", "sha256"] {
            if let Some(v) = entry.metadata.get(algo) {
                out.insert(algo.to_string(), v.clone());
            }
        }
        Ok(out)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        // No-op for REST API
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok("Google Drive API v3".to_string())
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: false,
            supports_password: false,
            supports_permissions: true,
            available_permissions: vec!["view".into(), "comment".into(), "edit".into()],
            ..Default::default()
        }
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        // Resolve path to file ID
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        // Create "anyone with link" permission
        // Google Drive roles: "reader", "commenter", "writer"
        // NOTE: expirationTime only works for type "user"/"group", NOT "anyone" - omitted
        let role = match options.permissions.as_deref() {
            Some("comment") | Some("commenter") => "commenter",
            Some("edit") | Some("writer") => "writer",
            _ => "reader",
        };
        let permission = serde_json::json!({
            "role": role,
            "type": "anyone"
        });

        let perm_url = format!("{}/files/{}/permissions", self.drive_api(), file.id);

        let response = self
            .client
            .post(&perm_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(permission.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            return Err(
                drive_error_from_response(response, "Failed to create share permission:").await,
            );
        }

        // Get the web view link
        let file_url = format!("{}/files/{}?fields=webViewLink", self.drive_api(), file.id);

        let response = self
            .client
            .get(&file_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            // Fallback to direct link
            return Ok(ShareLinkResult {
                url: format!(
                    "https://drive.google.com/file/d/{}/view?usp=sharing",
                    file.id
                ),
                password: None,
                expires_at: None,
            });
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct FileLink {
            web_view_link: Option<String>,
        }

        let link_response: FileLink = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Failed to parse response: {}", e)))?;

        let url = link_response.web_view_link.unwrap_or_else(|| {
            format!(
                "https://drive.google.com/file/d/{}/view?usp=sharing",
                file.id
            )
        });

        info!("Created share link for {}", path);
        Ok(ShareLinkResult {
            url,
            password: None,
            expires_at: None,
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
        // working. The real `files/<id>/copy` implementation lives on
        // `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Resolve source file
        let from_path_is_absolute = from.starts_with('/');
        let from_path = from.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = from_path.rfind('/') {
            (&from_path[..pos], &from_path[pos + 1..])
        } else {
            ("", from_path)
        };

        let parent_id = self
            .parent_folder_id(from_path_is_absolute, parent_path)
            .await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(from.to_string()))?;

        // Resolve destination parent
        let to_path_is_absolute = to.starts_with('/');
        let to_path = to.trim_matches('/');
        let (to_parent, to_name) = if let Some(pos) = to_path.rfind('/') {
            (&to_path[..pos], &to_path[pos + 1..])
        } else {
            ("", to_path)
        };

        let to_parent_id = self
            .parent_folder_id(to_path_is_absolute, to_parent)
            .await?;

        let metadata = serde_json::json!({
            "name": to_name,
            "parents": [to_parent_id]
        });

        // KE-B2.3: when --drive-cross-account-copy is active, append
        // `supportsAllDrives=true` so the copy succeeds when either the
        // source or destination lives on a Shared Drive. Without this
        // parameter Google returns 404 / 403 even when the OAuth scopes
        // are sufficient.
        let url = if self.cross_account_copy {
            format!(
                "{}/files/{}/copy?supportsAllDrives=true",
                self.drive_api(),
                file.id
            )
        } else {
            format!("{}/files/{}/copy", self.drive_api(), file.id)
        };

        // Read first: it can renew the token over the network.
        let auth = self.auth_header().await?;
        super::copy_stop::stop_if_requested()?;

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/json")
            .body(metadata.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Copy failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Copied {} to {}", from, to);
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

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let url = format!("{}/about?fields=storageQuota", self.drive_api());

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
                "About failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Quota {
            limit: Option<String>,
            usage: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AboutResponse {
            storage_quota: Quota,
        }

        let about: AboutResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        let total = about
            .storage_quota
            .limit
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let used = about
            .storage_quota
            .usage
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        Ok(StorageInfo {
            used,
            total,
            free: total.saturating_sub(used),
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
        let file_path_is_absolute = path.starts_with('/');
        let file_path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = file_path.rfind('/') {
            (&file_path[..pos], &file_path[pos + 1..])
        } else {
            ("", file_path)
        };

        let parent_id = self
            .parent_folder_id(file_path_is_absolute, parent_path)
            .await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
        // A Docs, Sheets or Slides file lists its revisions too; only their
        // download and restore are refused ([`refuse_workspace_revisions`]).
        self.revisions_of(&file).await
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        let file = self.revision_file(path).await?;
        let response = self.revision_response(&file.id, version_id).await?;
        // Written beside the destination and renamed over it once whole, as a
        // file download is: a cut answer leaves the file there untouched.
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        Self::write_revision(response, atomic.file_mut()).await?;
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })
    }

    /// Drive has no call that makes a revision current: the revision is
    /// fetched to a private temp file (0600, removed on every exit) and sent
    /// as a new revision of the same file, which keeps its id and history.
    /// The head revision is refused (NotSupported) before anything is sent.
    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        // The file id is resolved once: a file put at the path while the
        // revision downloads is left alone, the revision goes back to its own
        // file.
        let file = self.revision_file(path).await?;
        // Listed from that file, before and after, not from the path again:
        // the revision ids are its own. A listing that fails sends nothing.
        let listed = self
            .revisions_of(&file)
            .await
            .map_err(|e| super::restore_needs_its_listing(path, e))?;
        let selected = super::restore_preflight(&listed, path, version_id)?;
        // The head revision is the file itself: sending it again would only
        // add a copy of the current contents on top.
        if self
            .head_revision(&file.id)
            .await?
            .is_some_and(|head| head.id == version_id)
        {
            return Err(ProviderError::NotSupported(
                "This is already the current version".into(),
            ));
        }
        let temp = super::VersionTempFile::create_private("aeroftp_drive_version")
            .map_err(ProviderError::IoError)?;
        let response = self.revision_response(&file.id, version_id).await?;
        // Written in place: the temp file is this restore's own, and its 0600
        // stays (a sibling renamed over it would carry the umask's mode).
        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&temp.0)
            .await
            .map_err(ProviderError::IoError)?;
        Self::write_revision(response, &mut out).await?;
        drop(out);
        // The bytes must be the revision listed: a 200 of another length
        // would become the new head, which the check after cannot undo.
        let staged = tokio::fs::metadata(&temp.0)
            .await
            .map_err(ProviderError::IoError)?
            .len();
        if staged != selected.selected.size {
            return Err(ProviderError::TransferFailed(format!(
                "Revision {version_id} of {path} answered {staged} bytes and its history lists {}: \
                 nothing was restored",
                selected.selected.size
            )));
        }
        let local = temp.0.to_string_lossy().into_owned();
        // The head this upload made is the one the check after must find.
        let made = self
            .upload_into(&local, path, Some(file.id.clone()), None)
            .await?;
        // Without the revision it made, a later write of the same length
        // would read as this restore: the upload is reported, unconfirmed.
        let Some(made) = made else {
            return Err(super::applied_unconfirmed(format!(
                "revision {version_id} of {path} was uploaded as a new revision, but Drive's answer \
                 did not name it, so the restore is not confirmed: list its versions again"
            )));
        };
        let selected = selected.made_current(Some(made));
        let after = self.revisions_of(&file).await;
        super::restore_confirmed(after, path, &selected)
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        let file_path_is_absolute = path.starts_with('/');
        let file_path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = file_path.rfind('/') {
            (&file_path[..pos], &file_path[pos + 1..])
        } else {
            ("", file_path)
        };

        let parent_id = self
            .parent_folder_id(file_path_is_absolute, parent_path)
            .await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let url = format!(
            "{}/files/{}?fields=thumbnailLink",
            self.drive_api(),
            file.id
        );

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
                "Get thumbnail failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ThumbResponse {
            thumbnail_link: Option<String>,
        }

        let result: ThumbResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        result
            .thumbnail_link
            .ok_or_else(|| ProviderError::NotFound("No thumbnail available".to_string()))
    }

    fn supports_permissions(&self) -> bool {
        true
    }

    async fn list_permissions(
        &mut self,
        path: &str,
    ) -> Result<Vec<super::SharePermission>, ProviderError> {
        let file_path_is_absolute = path.starts_with('/');
        let file_path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = file_path.rfind('/') {
            (&file_path[..pos], &file_path[pos + 1..])
        } else {
            ("", file_path)
        };

        let parent_id = self
            .parent_folder_id(file_path_is_absolute, parent_path)
            .await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let url = format!(
            "{}/files/{}/permissions?fields=permissions(id,role,type,emailAddress)",
            self.drive_api(),
            file.id
        );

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
        #[serde(rename_all = "camelCase")]
        struct Permission {
            role: String,
            #[serde(rename = "type")]
            perm_type: String,
            email_address: Option<String>,
        }
        #[derive(Deserialize)]
        struct PermList {
            permissions: Vec<Permission>,
        }

        let list: PermList = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        Ok(list
            .permissions
            .iter()
            .map(|p| super::SharePermission {
                role: p.role.clone(),
                target_type: p.perm_type.clone(),
                target: p.email_address.clone().unwrap_or_default(),
            })
            .collect())
    }

    async fn add_permission(
        &mut self,
        path: &str,
        permission: &super::SharePermission,
    ) -> Result<(), ProviderError> {
        let file_path_is_absolute = path.starts_with('/');
        let file_path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = file_path.rfind('/') {
            (&file_path[..pos], &file_path[pos + 1..])
        } else {
            ("", file_path)
        };

        let parent_id = self
            .parent_folder_id(file_path_is_absolute, parent_path)
            .await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        let mut body = serde_json::json!({
            "role": permission.role,
            "type": permission.target_type,
        });

        if !permission.target.is_empty() {
            body["emailAddress"] = serde_json::Value::String(permission.target.clone());
        }

        let url = format!("{}/files/{}/permissions", self.drive_api(), file.id);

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

    fn supports_change_tracking(&self) -> bool {
        true
    }

    async fn get_change_token(&mut self) -> Result<String, ProviderError> {
        let url = format!("{}/changes/startPageToken", self.drive_api());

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
                "Get start page token failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct StartPageToken {
            start_page_token: String,
        }

        let result: StartPageToken = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        Ok(result.start_page_token)
    }

    async fn list_changes(
        &mut self,
        page_token: &str,
    ) -> Result<(Vec<super::ChangeEntry>, String), ProviderError> {
        let mut all_changes = Vec::new();
        let mut current_token = page_token.to_string();

        loop {
            let url = format!(
                "{}/changes?pageToken={}&fields=changes(fileId,file(name,mimeType,trashed),removed,time),newStartPageToken,nextPageToken&pageSize=1000",
                self.drive_api(), urlencoding::encode(&current_token)
            );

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
                    "List changes failed: {}",
                    sanitize_api_error(&text)
                )));
            }

            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct ChangeFile {
                name: Option<String>,
                mime_type: Option<String>,
                trashed: Option<bool>,
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Change {
                file_id: Option<String>,
                file: Option<ChangeFile>,
                removed: Option<bool>,
                time: Option<String>,
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct ChangeList {
                changes: Vec<Change>,
                new_start_page_token: Option<String>,
                next_page_token: Option<String>,
            }

            let list: ChangeList = response
                .json()
                .await
                .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

            for change in &list.changes {
                let removed = change.removed.unwrap_or(false)
                    || change
                        .file
                        .as_ref()
                        .and_then(|f| f.trashed)
                        .unwrap_or(false);
                let change_type = if removed { "deleted" } else { "modified" };

                all_changes.push(super::ChangeEntry {
                    file_id: change.file_id.clone().unwrap_or_default(),
                    name: change
                        .file
                        .as_ref()
                        .and_then(|f| f.name.clone())
                        .unwrap_or_default(),
                    change_type: change_type.to_string(),
                    mime_type: change.file.as_ref().and_then(|f| f.mime_type.clone()),
                    timestamp: change.time.clone(),
                    removed,
                });
            }

            if let Some(new_token) = list.new_start_page_token {
                return Ok((all_changes, new_token));
            } else if let Some(next) = list.next_page_token {
                current_token = next;
            } else {
                return Ok((all_changes, current_token));
            }
        }
    }

    async fn remove_permission(&mut self, path: &str, target: &str) -> Result<(), ProviderError> {
        // First list permissions to find the matching permission ID
        let perms = self.list_permissions(path).await?;
        let _matching = perms.iter().find(|p| p.target == target).ok_or_else(|| {
            ProviderError::NotFound(format!("Permission for {} not found", target))
        })?;

        // Need the actual permission ID from the API
        let file_path_is_absolute = path.starts_with('/');
        let file_path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = file_path.rfind('/') {
            (&file_path[..pos], &file_path[pos + 1..])
        } else {
            ("", file_path)
        };

        let parent_id = self
            .parent_folder_id(file_path_is_absolute, parent_path)
            .await?;

        let file = self
            .find_by_name(file_name, &parent_id)
            .await?
            .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        // List with IDs
        let url = format!(
            "{}/files/{}/permissions?fields=permissions(id,emailAddress)",
            self.drive_api(),
            file.id
        );

        let response = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PermId {
            id: String,
            email_address: Option<String>,
        }
        #[derive(Deserialize)]
        struct PermIdList {
            permissions: Vec<PermId>,
        }

        let list: PermIdList = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        let perm = list
            .permissions
            .iter()
            .find(|p| p.email_address.as_deref() == Some(target))
            .ok_or_else(|| {
                ProviderError::NotFound(format!("Permission for {} not found", target))
            })?;

        let delete_url = format!(
            "{}/files/{}/permissions/{}",
            self.drive_api(),
            file.id,
            perm.id
        );

        let del_response = self
            .client
            .delete(&delete_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !del_response.status().is_success() {
            let text = del_response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Remove permission failed: {}",
                sanitize_api_error(&text)
            )));
        }

        Ok(())
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: GDRIVE_RESUMABLE_THRESHOLD,
            multipart_part_size: GDRIVE_MULTIPART_PART_SIZE,
            // Drive's resumable session is single-stream: `Content-Range`
            // must be monotonically increasing. Sequential parts only.
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        }
    }

    // Shaped-graph multipart trait wiring (S2-T01).
    //
    // Drive's resumable upload session maps onto the multipart trait as
    // follows:
    //   1. `begin_multipart_upload` → POST `/files?uploadType=resumable`,
    //      read the `Location` header, embed it (plus `total_size` /
    //      `part_size` for offset math) inside `MultipartHandle.upload_id`
    //      as JSON. Drive uses the session URL itself as session identity.
    //   2. `upload_part` → PUT the session URL with `Content-Range:
    //      bytes A-B/T`. Drive returns `308 Resume Incomplete` for every
    //      non-final chunk and `200`/`201` for the closing chunk; all three
    //      count as success here.
    //   3. `complete_multipart_upload` → no-op: the last `upload_part`
    //      finalises the file when its `Content-Range` covers the closing
    //      byte. We still validate the part count matches the runner's
    //      computation so a runner bug surfaces as a typed error instead
    //      of silent truncation.
    //   4. `abort_multipart_upload` → best-effort DELETE on the session
    //      URL. Drive returns `499` on cancel; we ignore any non-2xx so
    //      the abort never re-raises over the original failure.
    //
    // Drive requires sequential parts (max_parallel = 1) so the runner
    // dispatches them in part-number order, which is exactly what
    // `Content-Range` monotonicity needs.

    async fn begin_multipart_upload(
        &mut self,
        remote_path: &str,
        total_size: u64,
        content_type: Option<&str>,
        local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if total_size == 0 {
            return Err(ProviderError::Other(
                "Drive multipart upload requires non-zero total_size".to_string(),
            ));
        }
        let session_url = self
            .open_resumable_session(remote_path, total_size, content_type, local_source_path)
            .await?;
        let meta = GDriveMultipartMeta {
            url: session_url,
            total: total_size,
            part: runner_part_size(total_size),
        };
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // DAG-P2-05: Drive's resumable-session PUT is a single send with a known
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
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let part_len = body.len();
        if part_len == 0 {
            return Err(ProviderError::Other(
                "Drive upload_part received empty data".to_string(),
            ));
        }
        let meta = GDriveMultipartMeta::decode(&handle.upload_id)?;
        if part_number == 0 {
            return Err(ProviderError::Other(
                "Drive upload_part requires 1-based part_number".to_string(),
            ));
        }
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(part_len)
            .ok_or_else(|| ProviderError::Other("Drive part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "Drive part {} exceeds declared total: offset {} + len {} > total {}",
                part_number, offset, part_len, meta.total
            )));
        }
        let range = format!("bytes {}-{}/{}", offset, end - 1, meta.total);

        let resp = self
            .client
            .put(&meta.url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Content-Range", &range)
            // DAG-P2-05: set an explicit length so the streamed (DiskSlice) body
            // is sent fixed-length, never chunked (the resumable PUT requires it).
            .header("Content-Length", part_len.to_string())
            .body(body.into_reqwest_body())
            .send()
            .await
            // The session URL carries the upload id: never in an error.
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let status = resp.status().as_u16();
        // 308 = Resume Incomplete (every non-final chunk).
        // 200 / 201 = session finalised.
        if status != 200 && status != 201 && status != 308 {
            // Reuse the shared error path so the Retry-After marker
            // convention (T-DEBT-05) bubbles up to the AIMD executor on
            // 429 / 403 rate-limit responses.
            return Err(drive_error_from_response(resp, "Drive part upload failed").await);
        }

        // 308 is "incomplete": it must have taken every byte sent so far, and
        // the last part must be answered 200 or 201, which closes the session
        // (the same rule as the sequential upload in `upload_into`).
        let last = end == meta.total;
        if status == 308 {
            let taken = drive_acknowledged_bytes(resp.headers())?;
            if last || taken != end {
                return Err(ProviderError::TransferFailed(format!(
                    "Google Drive took {taken} of {end} bytes sent and did not complete \
                     the upload: upload it again"
                )));
            }
        } else if !last {
            return Err(ProviderError::TransferFailed(format!(
                "Google Drive closed the upload after {end} of {} bytes: upload it again",
                meta.total
            )));
        }

        // Drive does not return per-part ETags; the session URL is the
        // receipt, and the part that closed it says so for the complete step.
        Ok(UploadedPart {
            part_number,
            etag: if last {
                DRIVE_UPLOAD_CLOSED.to_string()
            } else {
                String::new()
            },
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
        let meta = GDriveMultipartMeta::decode(&handle.upload_id)?;
        // Runner formula: parts = ceil(total / part). Defensive check that
        // every advertised part actually ran — a missing one means the
        // resumable session was never closed by a final PUT, which would
        // leave a silent ghost file on Drive.
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "Drive complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }
        // The count alone does not tell that Drive closed the session: only
        // the last part's 200 or 201 does.
        let closed = parts
            .iter()
            .max_by_key(|p| p.part_number)
            .is_some_and(|p| p.part_number as usize == expected && p.etag == DRIVE_UPLOAD_CLOSED);
        if !closed {
            return Err(ProviderError::TransferFailed(
                "Google Drive did not complete the upload: upload it again".to_string(),
            ));
        }
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        let meta = GDriveMultipartMeta::decode(&handle.upload_id)?;
        // Best-effort: ignore failures so the abort never masks the original
        // upload error. Drive returns 499 on cancel; treating it as success
        // matches the documented behaviour.
        let _ = self.client.delete(&meta.url).send().await;
        Ok(())
    }
}

/// One `revisions.list` page: its revisions, oldest first as Drive lists
/// them, and the token of the next page while more remain.
fn revision_page(body: &str) -> Result<(Vec<super::FileVersion>, Option<String>), ProviderError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct User {
        display_name: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Revision {
        id: String,
        modified_time: Option<String>,
        size: Option<String>,
        last_modifying_user: Option<User>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RevisionList {
        #[serde(default)]
        revisions: Vec<Revision>,
        next_page_token: Option<String>,
    }
    let list: RevisionList = serde_json::from_str(body).map_err(|e| {
        ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
    })?;
    let versions = list
        .revisions
        .into_iter()
        .map(|r| super::FileVersion {
            id: r.id,
            modified: r.modified_time,
            size: r.size.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0),
            modified_by: r.last_modifying_user.and_then(|u| u.display_name),
            deleted: false,
        })
        .collect();
    Ok((versions, list.next_page_token))
}

/// The revisions of every `revisions.list` page in the order every
/// `list_versions` answers in ([`super::versions_current_first`]). Drive
/// lists the head revision too, oldest first: the file's `headRevisionId`
/// names it. A head the list does not hold (a revision uploaded after the
/// list was read) is row 0 as `head` describes it, so a past revision is
/// never shown as the current one.
fn revisions_in_dialog_order(
    versions: Vec<super::FileVersion>,
    head: Option<super::FileVersion>,
) -> Result<Vec<super::FileVersion>, ProviderError> {
    let head_id = head.as_ref().map(|h| h.id.clone());
    super::versions_current_first(
        versions,
        |v| Some(&v.id) == head_id.as_ref(),
        || head,
        |v| super::version_time_millis(v.modified.as_deref()),
    )
}

#[cfg(test)]
mod tests {
    fn range(value: Option<&str>) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(value) = value {
            headers.insert("range", value.parse().unwrap());
        }
        headers
    }

    /// Missing: nothing kept yet (0). `bytes=0-N`: N + 1. A range that does
    /// not start at 0, an end that is not a number, or one past u64: refused,
    /// not read as a count.
    #[test]
    fn only_a_range_from_zero_counts_the_bytes_taken() {
        let taken = |value| super::drive_acknowledged_bytes(&range(value));
        assert_eq!(taken(None).unwrap(), 0);
        assert_eq!(taken(Some("bytes=0-99")).unwrap(), 100);
        for bad in [
            "bytes=5-99",
            "bytes=0-x",
            "bytes=0-",
            "items=0-99",
            "bytes=0-18446744073709551615",
        ] {
            assert!(taken(Some(bad)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn probe_contract_drive_root_is_not_a_missing_child() {
        let (mut provider, _) = provider_on_drive(&[]).await;
        assert!(provider.list("/").await.unwrap().is_empty());
        let root = provider.stat("/").await.unwrap();
        assert!(root.is_dir);
        assert!(provider.exists("/").await.unwrap());
    }

    #[tokio::test]
    async fn probe_contract_drive_lookup_follows_later_exact_name_pages() {
        let (mut provider, _) =
            provider_on_drive_paged(&[("upper", "A.txt", "root"), ("exact", "a.txt", "root")], 1)
                .await;
        let found = provider.stat("/a.txt").await.unwrap();
        assert_eq!(found.name, "a.txt");
        assert!(provider.exists("/a.txt").await.unwrap());
        assert!(!provider.exists("/missing").await.unwrap());
    }

    #[tokio::test]
    async fn probe_contract_drive_refuses_incomplete_or_stalled_searches() {
        for incomplete in [false, true] {
            let app = axum::Router::new().fallback(axum::routing::get(move || async move {
                axum::Json(serde_json::json!({"files":[], "nextPageToken":"same", "incompleteSearch":incomplete}))
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut provider = test_provider();
            provider.connected = true;
            provider.api_origin_override = Some(format!("http://{addr}"));
            provider.test_access_token = Some("t".into());
            let outcome = provider.exists("/missing").await;
            server.abort();
            assert!(
                matches!(outcome, Err(ProviderError::ParseError(_))),
                "{outcome:?}"
            );
        }
    }

    use super::*;

    /// A replace uploads the new content as a revision of the file already
    /// there, in one request: the snapshot and `supports_atomic_replace` both
    /// say so.
    #[tokio::test]
    async fn atomic_rename_is_supported_and_agrees_with_replace() {
        let mut provider = test_provider();
        assert_eq!(
            provider.transfer_capabilities().atomic_rename,
            crate::transfer_dag::Capability::Supported
        );
        assert!(provider.supports_atomic_replace().await.unwrap());
    }

    fn test_provider() -> GoogleDriveProvider {
        GoogleDriveProvider::new(GoogleDriveConfig::new("cid", "csec"))
    }

    fn connect_account_for_test(provider: &mut GoogleDriveProvider, permission_id: &str) {
        provider.connected = true;
        provider.apply_account_response(&serde_json::json!({
            "user": {
                "emailAddress": "shared@example.test",
                "permissionId": permission_id
            }
        }));
    }

    #[tokio::test]
    async fn google_drive_identity_uses_permission_id_and_resume_falls_back_to_email() {
        let mut provider = test_provider();
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.resume_account().is_none());

        connect_account_for_test(&mut provider, "permission-a");
        let stable = serde_json::json!(["googledrive", "permission-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));
        assert!(!stable.contains("shared@example.test"));

        connect_account_for_test(&mut provider, "permission-a");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));

        connect_account_for_test(&mut provider, "permission-b");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        provider.apply_account_response(&serde_json::json!({
            "user": {"emailAddress": "fallback@example.test"}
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
    async fn google_drive_unauthenticated_reconnect_clears_identity() {
        let mut provider = test_provider().with_profile_id("missing-google-drive-stable-identity");
        connect_account_for_test(&mut provider, "permission-a");
        assert!(!provider.is_authenticated());

        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.resume_account().is_none());
    }

    #[test]
    fn requested86_empty_response_is_an_empty_file_list() {
        let list: DriveFileList = serde_json::from_str("{}").expect("valid empty Drive response");
        assert!(list.files.is_empty());
        assert!(list.next_page_token.is_none());
        assert!(!list.incomplete_search);
        list.require_complete().expect("complete empty list");
    }

    #[test]
    fn requested86_malformed_files_are_not_an_empty_list() {
        for response in [
            r#"{"files":null}"#,
            r#"{"files":{}}"#,
            r#"{"files":"invalid"}"#,
            r#"{"files":[{}]}"#,
            r#"{"files":[{"id":"TARGET","name":"missing.txt"}]}"#,
        ] {
            assert!(
                serde_json::from_str::<DriveFileList>(response).is_err(),
                "{response}"
            );
        }
    }

    /// Requested 126: a search stays under its folder and reports real paths.
    /// It used to ask the whole account, and to label a hit anywhere as
    /// `<folder>/<name>`, which a caller could then delete.
    #[tokio::test]
    async fn find_stays_under_its_folder_with_real_paths() {
        use serde_json::json;
        const FOLDER: &str = "application/vnd.google-apps.folder";
        let tree = [
            ("D", "root", "docs", FOLDER),
            ("O", "root", "other", FOLDER),
            ("A", "D", "a.txt", "text/plain"),
            ("S", "D", "sub", FOLDER),
            ("B", "S", "a.txt", "text/plain"),
            ("C", "O", "a.txt", "text/plain"),
        ];
        let app = axum::Router::new().fallback(axum::routing::get(
            move |req: axum::extract::Request| async move {
                let url = reqwest::Url::parse(&format!("http://fixture{}", req.uri())).unwrap();
                let q = url
                    .query_pairs()
                    .find(|(key, _)| key == "q")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                assert!(!q.contains("fullText"), "an account-wide search: {q}");
                let files: Vec<_> = tree
                    .iter()
                    .filter(|(_, parent, name, _)| {
                        q.contains(&format!("'{parent}' in parents"))
                            && (!q.contains("name='") || q.contains(&format!("name='{name}'")))
                    })
                    .map(|(id, _, name, mime)| {
                        json!({"id": id, "name": name, "mimeType": mime, "parents": []})
                    })
                    .collect();
                axum::Json(json!({"files": files, "incompleteSearch": false}))
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".into());

        let mut found: Vec<String> = provider
            .find("/docs", "a.txt")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        found.sort();
        server.abort();
        assert_eq!(found, ["/docs/a.txt", "/docs/sub/a.txt"]);
    }

    /// Requested 114: a file rewritten while its chunks go up is not published
    /// as a mixture of two versions: the last chunk, which commits, never leaves.
    #[tokio::test]
    async fn a_file_rewritten_during_a_resumable_upload_is_not_published() {
        rewritten_during_a_resumable_upload(11 * 1024 * 1024 + 1).await;
    }

    /// The same size is not the same file: the date gives the rewrite away.
    #[tokio::test]
    async fn a_same_size_rewrite_during_the_upload_is_not_published() {
        rewritten_during_a_resumable_upload(11 * 1024 * 1024).await;
    }

    async fn rewritten_during_a_resumable_upload(rewritten: usize) {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![b'a'; 11 * 1024 * 1024]).unwrap();
        let chunks: Arc<Mutex<Vec<String>>> = Arc::default();
        let cancels: Arc<Mutex<u32>> = Arc::default();
        let (seen, path, cancelled) = (chunks.clone(), local.clone(), cancels.clone());
        let origin: Arc<Mutex<String>> = Arc::default();
        let session_origin = origin.clone();
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (seen, path, origin, cancelled) = (
                    seen.clone(),
                    path.clone(),
                    session_origin.clone(),
                    cancelled.clone(),
                );
                async move {
                    use axum::response::IntoResponse;
                    if req.method() == axum::http::Method::DELETE && req.uri().path() == "/session"
                    {
                        *cancelled.lock().unwrap() += 1;
                        return axum::http::StatusCode::NO_CONTENT.into_response();
                    }
                    let range = req
                        .headers()
                        .get("content-range")
                        .map(|v| v.to_str().unwrap().to_string());
                    if let Some(range) = range {
                        // An answer before the body is read resets the
                        // connection on Windows.
                        axum::body::to_bytes(req.into_body(), usize::MAX)
                            .await
                            .unwrap();
                        // Drive's 308 names the bytes it holds: every one
                        // of this chunk.
                        let held = range
                            .trim_start_matches("bytes ")
                            .split(['-', '/'])
                            .nth(1)
                            .unwrap_or("0")
                            .to_string();
                        seen.lock().unwrap().push(range);
                        // `write` moves the modification time as well as the
                        // bytes. The same-size case needs that date to move.
                        // The different-size case puts the old date back, so
                        // a size check that disappeared would let this pass.
                        let original_modified =
                            std::fs::metadata(&path).unwrap().modified().unwrap();
                        std::fs::write(&path, vec![b'b'; rewritten]).unwrap();
                        let stamp = if rewritten == 11 * 1024 * 1024 {
                            std::time::SystemTime::now() + std::time::Duration::from_secs(3600)
                        } else {
                            original_modified
                        };
                        std::fs::File::options()
                            .write(true)
                            .open(&path)
                            .unwrap()
                            .set_modified(stamp)
                            .unwrap();
                        return (
                            axum::http::StatusCode::PERMANENT_REDIRECT,
                            [("range", format!("bytes=0-{held}"))],
                        )
                            .into_response();
                    }
                    if req
                        .uri()
                        .query()
                        .unwrap_or("")
                        .contains("uploadType=resumable")
                    {
                        let location = format!("{}/session", origin.lock().unwrap());
                        return (axum::http::StatusCode::OK, [("location", location)])
                            .into_response();
                    }
                    axum::Json(serde_json::json!({"files": [], "incompleteSearch": false}))
                        .into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *origin.lock().unwrap() = format!("http://{addr}");
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".into());

        let original_modified = std::fs::metadata(&local).unwrap().modified().unwrap();
        let outcome = provider
            .upload(local.to_str().unwrap(), "/big.bin", None)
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
        assert_eq!(
            chunks.lock().unwrap().len(),
            1,
            "the committing chunk must not leave"
        );
        assert_eq!(*cancels.lock().unwrap(), 1, "the session is cancelled");
    }

    /// Exercise the actual purge path with Drive search pages that may omit
    /// `files`, returning only the fields selected by the request. Record
    /// every request, including any irreversible DELETE.
    async fn requested86_purge_with_search_pages(
        pages: Vec<serde_json::Value>,
    ) -> (Result<bool, ProviderError>, Vec<String>) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};

        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&requests);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                let pages = pages.clone();
                async move {
                    if req.method() == axum::http::Method::GET
                        && req.uri().path() == "/drive/v3/files"
                    {
                        let url =
                            reqwest::Url::parse(&format!("http://fixture{}", req.uri())).unwrap();
                        let page = url
                            .query_pairs()
                            .find(|(key, _)| key == "pageToken")
                            .map(|(_, value)| value.parse::<usize>().unwrap())
                            .unwrap_or(0);
                        seen.lock().unwrap().push(format!("GET page {page}"));
                        let fields = url
                            .query_pairs()
                            .find(|(key, _)| key == "fields")
                            .expect("Drive search must select response fields")
                            .1
                            .into_owned();
                        let (file_fields, list_fields) = fields
                            .strip_prefix("files(")
                            .and_then(|fields| fields.split_once(')'))
                            .expect("fixture expects a flat files field selection");
                        let mut body = pages[page].clone();
                        if let Some(files) = body.get_mut("files").and_then(|v| v.as_array_mut()) {
                            for file in files {
                                file.as_object_mut().unwrap().retain(|key, _| {
                                    file_fields.split(',').any(|field| field == key)
                                });
                            }
                        }
                        body.as_object_mut().unwrap().retain(|key, _| {
                            key == "files" || list_fields.split(',').any(|field| field == key)
                        });
                        return axum::Json(body).into_response();
                    }
                    seen.lock()
                        .unwrap()
                        .push(format!("{} {}", req.method(), req.uri().path()));
                    if req.method() == axum::http::Method::DELETE {
                        axum::http::StatusCode::NO_CONTENT.into_response()
                    } else {
                        axum::http::StatusCode::BAD_REQUEST.into_response()
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".into());
        let outcome = provider.delete_permanent("/missing.txt").await;
        server.abort();
        let requests = requests.lock().unwrap().clone();
        (outcome, requests)
    }

    #[tokio::test]
    async fn requested86_empty_trash_search_does_not_delete() {
        let (outcome, requests) =
            requested86_purge_with_search_pages(vec![serde_json::json!({})]).await;
        assert!(!outcome.expect("empty search is already purged"));
        assert_eq!(requests, ["GET page 0"]);
    }

    #[tokio::test]
    async fn requested86_matching_trash_item_uses_only_requested_fields() {
        let (outcome, requests) = requested86_purge_with_search_pages(vec![serde_json::json!({
            "files":[{"id":"TARGET", "name":"missing.txt", "mimeType":"text/plain"}]
        })])
        .await;
        assert!(outcome.expect("purge using metadata actually requested from Drive"));
        assert_eq!(requests, ["GET page 0", "DELETE /drive/v3/files/TARGET"]);
    }

    #[tokio::test]
    async fn requested86_empty_page_still_follows_next_page() {
        let (outcome, requests) = requested86_purge_with_search_pages(vec![
            serde_json::json!({"nextPageToken":"1"}),
            serde_json::json!({"files":[{
                "id":"TARGET", "name":"missing.txt", "mimeType":"text/plain"
            }]}),
        ])
        .await;
        assert!(outcome.expect("purge the exact item on the next page"));
        assert_eq!(
            requests,
            ["GET page 0", "GET page 1", "DELETE /drive/v3/files/TARGET"]
        );
    }

    #[tokio::test]
    async fn requested86_incomplete_empty_search_still_refuses_purge() {
        let (outcome, requests) =
            requested86_purge_with_search_pages(vec![serde_json::json!({"incompleteSearch":true})])
                .await;
        assert!(
            matches!(outcome, Err(ProviderError::ParseError(ref message))
            if message.contains("incomplete search")),
            "{outcome:?}"
        );
        assert_eq!(requests, ["GET page 0"]);
    }

    /// Upload a 300 KB file through the multipart upload to a local double
    /// answering `status`; returns the outcome and the progress updates.
    async fn simple_upload_against_fixture(
        status: u16,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![
            Route::get("/drive/v3/files", 200, r#"{"files":[]}"#),
            Route::post("/upload/drive/v3/files", status, r#"{"id":"F"}"#),
        ])
        .await;
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// #368: the multipart upload, every file up to 5 MB, was read whole into
    /// memory and reported only the total after Drive's answer. It now
    /// streams from disk, the bar follows the bytes going out and reaches 100
    /// only on success.
    #[tokio::test]
    async fn simple_upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) = simple_upload_against_fixture(200).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) = simple_upload_against_fixture(500).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    /// A Drive API double holding `tree` as `(id, name, parent id)`, a name
    /// without a dot being a folder unless its id starts with `file:`, and
    /// the parent `trash:P` standing for an
    /// item trashed from the folder `P`. It answers the `name='..' and '..'
    /// in parents` searches, of the live items or, with `trashed=true`, of
    /// the trash (the folder part optional there), ignoring letter case as
    /// Drive's do, a download (`alt=media`) of
    /// `id` with `content of id`, and accepts every PATCH, POST and DELETE,
    /// uploads included. Returns a provider pointed at it and every PATCH as
    /// `id body`, POST as `POST path` and DELETE as `DELETE id`.
    async fn provider_on_drive(
        tree: &'static [(&'static str, &'static str, &'static str)],
    ) -> (
        GoogleDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_on_drive_paged(tree, usize::MAX).await
    }

    /// A Drive double's answer for a file's revisions and its head: r1 (the
    /// 13 bytes "content of r1" the doubles send for it) and r2 on top; once
    /// a PATCH sent new contents, r3 (those 13 bytes) on top. `None` for any
    /// other request.
    fn drive_revisions_answer(url: &reqwest::Url, patched: bool) -> Option<serde_json::Value> {
        let revision = |id: &str, size: &str, day: u8| {
            serde_json::json!({ "id": id, "size": size,
                "modifiedTime": format!("2026-11-0{day}T10:00:00Z") })
        };
        let mut revisions = vec![revision("r1", "13", 1), revision("r2", "5", 2)];
        if patched {
            revisions.push(revision("r3", "13", 3));
        }
        if url.path().ends_with("/revisions") {
            return Some(serde_json::json!({ "revisions": revisions }));
        }
        let fields = url
            .query_pairs()
            .find(|(k, _)| k == "fields")
            .map(|(_, v)| v.to_string())
            .unwrap_or_default();
        if !fields.starts_with("headRevisionId") {
            return None;
        }
        let head = revisions.last()?;
        // Drive gives no head revision id to a Docs, Sheets or Slides file
        // (the doubles' ids starting with G).
        if url
            .path()
            .rsplit('/')
            .next()
            .is_some_and(|id| id.starts_with('G'))
        {
            return Some(serde_json::json!({ "modifiedTime": head["modifiedTime"] }));
        }
        Some(
            serde_json::json!({ "headRevisionId": head["id"], "size": head["size"],
            "modifiedTime": head["modifiedTime"] }),
        )
    }

    /// [`provider_on_drive`] answering a search `page_size` files at a time,
    /// with a `nextPageToken` while files remain.
    async fn provider_on_drive_paged(
        tree: &'static [(&'static str, &'static str, &'static str)],
        page_size: usize,
    ) -> (
        GoogleDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let patches: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&patches);
        let patched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (seen, patched) = (Arc::clone(&seen), Arc::clone(&patched));
                async move {
                    let method = req.method().as_str().to_string();
                    let url = reqwest::Url::parse(&format!("http://h{}", req.uri())).unwrap();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                        .await
                        .unwrap();
                    if method == "PATCH" {
                        patched.store(true, std::sync::atomic::Ordering::SeqCst);
                        let id = url.path().rsplit('/').next().unwrap_or("").to_string();
                        seen.lock()
                            .unwrap()
                            .push(format!("{id} {}", String::from_utf8_lossy(&body)));
                        // The upload made r3, the head the history shows after it.
                        return axum::Json(serde_json::json!({ "id": id, "headRevisionId": "r3" }))
                            .into_response();
                    }
                    if method == "POST" {
                        seen.lock().unwrap().push(format!("POST {}", url.path()));
                        return axum::Json(serde_json::json!({ "id": "CREATED" })).into_response();
                    }
                    if method == "DELETE" {
                        let id = url.path().rsplit('/').next().unwrap_or("").to_string();
                        seen.lock().unwrap().push(format!("DELETE {id}"));
                        return axum::http::StatusCode::NO_CONTENT.into_response();
                    }
                    if url.query_pairs().any(|(k, v)| k == "alt" && v == "media") {
                        let id = url.path().rsplit('/').next().unwrap_or("").to_string();
                        return format!("content of {id}").into_response();
                    }
                    if let Some(answer) = drive_revisions_answer(
                        &url,
                        patched.load(std::sync::atomic::Ordering::SeqCst),
                    ) {
                        return axum::Json(answer).into_response();
                    }
                    let mime_of = |id: &str, n: &str| {
                        if id.starts_with("file:") {
                            "application/octet-stream"
                        } else if n.ends_with(".gdoc") {
                            "application/vnd.google-apps.document"
                        } else if n.contains('.') {
                            "text/plain"
                        } else {
                            "application/vnd.google-apps.folder"
                        }
                    };
                    // `files/<id>` alone: that item's own metadata, 404 for
                    // an id the tree does not hold.
                    if method == "GET" && !url.query_pairs().any(|(k, _)| k == "q") {
                        let id = url.path().rsplit('/').next().unwrap_or("");
                        if url.path().starts_with("/files/") || url.path().contains("/files/") {
                            if id == "root" {
                                return axum::Json(serde_json::json!({ "id": "ROOT-ID" }))
                                    .into_response();
                            }
                            return match tree.iter().find(|(i, _, _)| *i == id) {
                                Some((i, n, p)) => {
                                    let (parent, trashed) = match p.strip_prefix("trash:") {
                                        Some(from) => (from, true),
                                        None => (*p, false),
                                    };
                                    let parent = if parent == "root" { "ROOT-ID" } else { parent };
                                    axum::Json(serde_json::json!({
                                        "id": i, "name": n, "mimeType": mime_of(i, n),
                                        "parents": [parent], "trashed": trashed,
                                    }))
                                    .into_response()
                                }
                                None => axum::http::StatusCode::NOT_FOUND.into_response(),
                            };
                        }
                    }
                    let q = url
                        .query_pairs()
                        .find(|(k, _)| k == "q")
                        .map(|(_, v)| v.to_string())
                        .unwrap_or_default();
                    // The children of `P`: `'P' in parents and trashed=false`.
                    let children_of = q
                        .strip_prefix('\'')
                        .and_then(|r| r.split_once("' in parents"))
                        .map(|(p, _)| p.to_string());
                    // `name='N' and 'P' in parents and trashed=B`, the folder
                    // part optional: an item trashed from `P` has the parent
                    // `trash:P`.
                    let trashed = q.ends_with("trashed=true");
                    let name = q.strip_prefix("name='").and_then(|rest| {
                        let (name, rest) = rest.split_once("' and ")?;
                        let parent = rest
                            .strip_prefix('\'')
                            .and_then(|r| r.split_once("' in parents"))
                            .map(|(p, _)| p.to_string())
                            // Drive takes the root's real id for its alias.
                            .map(|p| {
                                if p == "ROOT-ID" {
                                    "root".to_string()
                                } else {
                                    p
                                }
                            });
                        Some((name.to_string(), parent))
                    });
                    let files: Vec<serde_json::Value> = match name {
                        Some((name, parent)) => tree
                            .iter()
                            .filter(|(id, n, p)| {
                                let in_parent = match (&parent, p.strip_prefix("trash:")) {
                                    (Some(want), Some(from)) => trashed && from == want,
                                    (None, Some(_)) => trashed,
                                    (Some(want), None) => !trashed && p == want,
                                    (None, None) => false,
                                };
                                let folder_only =
                                    q.contains("mimeType='application/vnd.google-apps.folder'");
                                let is_folder = !id.starts_with("file:") && !n.contains('.');
                                n.eq_ignore_ascii_case(&name)
                                    && in_parent
                                    && (!folder_only || is_folder)
                            })
                            .map(|(id, n, p)| {
                                let mime = if id.starts_with("file:") {
                                    "application/octet-stream"
                                } else if n.ends_with(".gdoc") {
                                    "application/vnd.google-apps.document"
                                } else if n.contains('.') {
                                    "text/plain"
                                } else {
                                    "application/vnd.google-apps.folder"
                                };
                                serde_json::json!({
                                    "id": id, "name": n, "mimeType": mime, "parents": [p],
                                })
                            })
                            .collect(),
                        None => match &children_of {
                            Some(parent) if !trashed => tree
                                .iter()
                                .filter(|(_, _, p)| p == parent)
                                .map(|(id, n, p)| {
                                    serde_json::json!({
                                        "id": id, "name": n, "mimeType": mime_of(id, n),
                                        "parents": [p],
                                    })
                                })
                                .collect(),
                            _ => Vec::new(),
                        },
                    };
                    let from: usize = url
                        .query_pairs()
                        .find(|(k, _)| k == "pageToken")
                        .and_then(|(_, v)| v.parse().ok())
                        .unwrap_or(0);
                    let to = files.len().min(from.saturating_add(page_size));
                    let next = (to < files.len()).then(|| to.to_string());
                    axum::Json(serde_json::json!({
                        "files": files[from.min(files.len())..to],
                        "nextPageToken": next,
                    }))
                    .into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        (provider, patches)
    }

    /// Drive keeps two folders with one name side by side, so mkdir looks the
    /// name up first. A lookup the server did not answer (here a 503) used to
    /// fall through to the create, making the duplicate the lookup prevents.
    /// The error is returned, with its status, and nothing is created.
    #[tokio::test]
    async fn mkdir_creates_nothing_when_the_name_lookup_fails() {
        use std::sync::{Arc, Mutex};
        let posts: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&posts);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    if req.method() == axum::http::Method::POST {
                        seen.lock().unwrap().push(req.uri().to_string());
                        return (axum::http::StatusCode::OK, r#"{"id":"NEW"}"#);
                    }
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        r#"{"error":{"code":503,"message":"backend error"}}"#,
                    )
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());

        let outcome = provider.mkdir("/new").await;

        match outcome {
            Err(ProviderError::Other(message)) => {
                assert!(message.contains("503"), "{message}")
            }
            other => panic!("the failed lookup must be returned: {other:?}"),
        }
        {
            let seen_posts = posts.lock().unwrap().clone();
            assert!(seen_posts.is_empty(), "{:?}", seen_posts);
        }
    }

    /// A file of the folder's name listed before the folder, on the same
    /// page or a page before it, does not hide the folder: mkdir asks for
    /// folders only, reads on past the file, answers AlreadyExists and
    /// creates nothing.
    #[tokio::test]
    async fn mkdir_finds_the_folder_behind_a_file_of_its_name() {
        use std::sync::{Arc, Mutex};
        for split in [false, true] {
            let requests: Arc<Mutex<Vec<String>>> = Arc::default();
            let seen = Arc::clone(&requests);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let seen = Arc::clone(&seen);
                    async move {
                        let uri = req.uri().to_string();
                        seen.lock().unwrap().push(format!("{} {uri}", req.method()));
                        let file = r#"{"id":"F","name":"docs","mimeType":"text/plain"}"#;
                        let folder = r#"{"id":"D","name":"docs","mimeType":"application/vnd.google-apps.folder"}"#;
                        let body = match (split, uri.contains("pageToken=p2")) {
                            (false, _) => format!(r#"{{"files":[{file},{folder}]}}"#),
                            (true, false) => {
                                format!(r#"{{"files":[{file}],"nextPageToken":"p2"}}"#)
                            }
                            (true, true) => format!(r#"{{"files":[{folder}]}}"#),
                        };
                        (axum::http::StatusCode::OK, body)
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
            let outcome = provider.mkdir("/docs").await;
            server.abort();
            assert!(
                matches!(&outcome, Err(ProviderError::AlreadyExists(_))),
                "split {split}: {outcome:?}"
            );
            let requests = requests.lock().unwrap();
            assert!(
                requests.iter().all(|r| !r.starts_with("POST")),
                "{requests:?}"
            );
            assert!(
                requests[0].contains(&*urlencoding::encode(
                    "mimeType='application/vnd.google-apps.folder'"
                )),
                "{requests:?}"
            );
        }
    }

    /// After `/a` moved to `/b`, the cache still mapped `/a` (and `/a/sub`)
    /// to the moved folder: a new `/a` resolved to `/b`, and deleting `/a/x`
    /// deleted `/b/x`.
    #[tokio::test]
    async fn renaming_a_folder_forgets_its_cached_path_and_everything_under_it() {
        let (mut p, patches) = provider_on_drive(&[("A", "a", "root")]).await;
        for (path, id) in [("/a", "A"), ("/a/sub", "SUB"), ("/ab", "AB")] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        p.rename("/a", "/b").await.expect("rename");
        assert_eq!(patches.lock().unwrap().len(), 1);
        assert!(!p.folder_cache.contains_key("/a"));
        assert!(!p.folder_cache.contains_key("/a/sub"));
        assert!(
            p.folder_cache.contains_key("/ab"),
            "a sibling sharing the prefix stays"
        );
    }

    #[tokio::test]
    async fn deleting_a_folder_forgets_its_cached_path_and_everything_under_it() {
        let (mut p, _) = provider_on_drive(&[("A", "a", "root")]).await;
        for (path, id) in [("/a", "A"), ("/a/sub", "SUB")] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        p.rmdir("/a").await.expect("rmdir");
        assert!(!p.folder_cache.contains_key("/a"));
        assert!(!p.folder_cache.contains_key("/a/sub"));
    }

    /// A small local file to upload.
    fn local_file() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"new").unwrap();
        file
    }

    /// Drive's name search ignores letter case and Drive keeps `A.txt` and
    /// `a.txt` as two files: an upload of `a.txt` beside `A.txt` found
    /// `A.txt` and sent the content as a new revision of it. It creates
    /// `a.txt` and leaves `A.txt` alone.
    #[tokio::test]
    async fn an_upload_does_not_overwrite_a_file_of_another_case() {
        let (mut p, changes) = provider_on_drive(&[("UP", "A.txt", "root")]).await;
        let file = local_file();
        p.upload(file.path().to_str().unwrap(), "/a.txt", None)
            .await
            .expect("upload");
        assert_eq!(*changes.lock().unwrap(), ["POST /upload/drive/v3/files"]);
    }

    /// A replace onto `a.txt` took `A.txt` for the file to replace: the new
    /// content became a revision of `A.txt`. With no `a.txt` there, the
    /// replace is the rename.
    #[tokio::test]
    async fn a_replace_does_not_take_a_file_of_another_case_for_the_old_one() {
        let (mut p, changes) =
            provider_on_drive(&[("UP", "A.txt", "root"), ("NEW", "x.txt", "root")]).await;
        p.replace("/x.txt", "/a.txt").await.expect("replace");
        let changes = changes.lock().unwrap().clone();
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert!(
            changes[0].starts_with(r#"NEW {"name":"a.txt""#),
            "{changes:?}"
        );
    }

    /// A Google Docs file has no revision Drive sends: its revisions are
    /// listed, the latest first as its current contents although its head
    /// names no revision id, their download and restore refused with the
    /// way to the editor's history, and nothing is fetched or uploaded.
    #[tokio::test]
    async fn a_google_docs_file_offers_no_revision_to_fetch() {
        let (mut p, changes) = provider_on_drive(&[("G1", "notes.gdoc", "root")]).await;
        let local = tempfile::tempdir().unwrap();
        let local = local.path().join("v").to_string_lossy().into_owned();
        let docs = |r: Result<(), ProviderError>| matches!(r, Err(ProviderError::NotSupported(m)) if m.contains("Version history"));
        let listed = p.list_versions("/notes.gdoc").await.expect("revisions");
        let rows: Vec<&str> = listed.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(rows, ["r2", "r1"], "{listed:?}");
        assert!(docs(p.download_version("/notes.gdoc", "r1", &local).await));
        assert!(docs(p.restore_version("/notes.gdoc", "r1").await));
        assert!(changes.lock().unwrap().is_empty());
        assert!(!std::path::Path::new(&local).exists());
    }

    /// A Drive double for a restore of r1 (13 bytes listed) of a.txt (F1,
    /// head r2): r1 answers `body`; the upload answers that it made
    /// `made` (an empty one: no head named); after it the history holds r3 on top, and r4 (13 bytes, by
    /// someone else) above it when `later`. Each PATCH is recorded.
    async fn drive_restore_double(
        made: &'static str,
        later: bool,
        body: &'static str,
    ) -> (
        GoogleDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let patched = Arc::new(AtomicBool::new(false));
        let app = axum::Router::new().fallback(axum::routing::any(
            // The body is read whole before answering: an upload answered
            // while its bytes are still being sent can see its connection
            // closed under it.
            move |method: axum::http::Method, uri: axum::http::Uri, _body: axum::body::Bytes| {
                let (log, patched) = (Arc::clone(&log), Arc::clone(&patched));
                async move {
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    if method == axum::http::Method::PATCH {
                        log.lock().unwrap().push(format!("PATCH {}", url.path()));
                        patched.store(true, Ordering::SeqCst);
                        // An empty `made`: the answer names no head.
                        let answer = if made.is_empty() {
                            serde_json::json!({"id": "F1"})
                        } else {
                            serde_json::json!({"id": "F1", "headRevisionId": made})
                        };
                        return axum::Json(answer).into_response();
                    }
                    if url.query_pairs().any(|(k, v)| k == "alt" && v == "media") {
                        return body.into_response();
                    }
                    let revision = |id: &str, size: &str, day: u8| {
                        serde_json::json!({ "id": id, "size": size,
                            "modifiedTime": format!("2026-11-0{day}T10:00:00Z") })
                    };
                    let mut revisions = vec![revision("r1", "13", 1), revision("r2", "5", 2)];
                    if patched.load(Ordering::SeqCst) {
                        revisions.push(revision("r3", "13", 3));
                        if later {
                            revisions.push(revision("r4", "13", 4));
                        }
                    }
                    let head = revisions.last().unwrap().clone();
                    match url.path() {
                        "/drive/v3/files/F1/revisions" => {
                            axum::Json(serde_json::json!({ "revisions": revisions })).into_response()
                        }
                        "/drive/v3/files/F1" => axum::Json(serde_json::json!({
                            "headRevisionId": head["id"], "size": head["size"],
                            "modifiedTime": head["modifiedTime"]
                        }))
                        .into_response(),
                        _ => axum::Json(serde_json::json!({ "files": [
                            { "id": "F1", "name": "a.txt", "mimeType": "text/plain", "parents": ["root"] }
                        ]}))
                        .into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        (provider, seen)
    }

    /// A Drive restore is confirmed by the head its upload made: that head
    /// on top is the restore, a later write of the same size on top is not;
    /// and a revision answered with another length than its history lists is
    /// never uploaded.
    #[tokio::test]
    async fn a_drive_restore_is_confirmed_by_the_head_its_upload_made() {
        let (mut provider, _) = drive_restore_double("r3", false, "content of r1").await;
        provider
            .restore_version("/a.txt", "r1")
            .await
            .expect("the head the upload made is on top");

        let (mut provider, _) = drive_restore_double("r3", true, "content of r1").await;
        let later = provider.restore_version("/a.txt", "r1").await;
        assert!(
            matches!(&later, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
            "{later:?}"
        );

        // An upload answer that names no head, then a 13-byte head by
        // someone else: unconfirmed, never success by its size.
        let (mut provider, patches) = drive_restore_double("", true, "content of r1").await;
        let unnamed = provider.restore_version("/a.txt", "r1").await;
        assert!(
            matches!(&unnamed, Err(ProviderError::TransferFailed(m)) if m.contains("did not name it")),
            "{unnamed:?}"
        );
        assert_eq!(patches.lock().unwrap().len(), 1, "the upload was sent");

        let (mut provider, patches) = drive_restore_double("r3", false, "four").await;
        let short = provider.restore_version("/a.txt", "r1").await;
        assert!(
            matches!(&short, Err(ProviderError::TransferFailed(m)) if m.contains("answered 4 bytes")),
            "{short:?}"
        );
        assert!(
            patches.lock().unwrap().is_empty(),
            "{:?}",
            patches.lock().unwrap()
        );
    }

    /// Drive cannot make a revision current: a restore fetches it and sends
    /// it as a new revision of the same file id, and leaves no temp file.
    #[tokio::test]
    async fn a_drive_revision_is_restored_as_a_new_revision_of_the_same_file() {
        crate::providers::LAST_PRIVATE_VERSION_TEMP.with(|last| *last.borrow_mut() = None);
        let (mut p, changes) = provider_on_drive(&[("F1", "a.txt", "root")]).await;
        p.restore_version("/a.txt", "r1").await.expect("restore");
        let changes = changes.lock().unwrap().clone();
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert!(
            changes[0].starts_with("F1 ") && changes[0].contains("content of r1"),
            "{changes:?}"
        );
        let temp = crate::providers::LAST_PRIVATE_VERSION_TEMP
            .with(|last| last.borrow().clone())
            .expect("the restore made its temp file on this thread");
        assert!(!temp.exists(), "{temp:?} left behind");
    }

    /// A file put at the path while the revision downloads (F2 replacing
    /// F1) is left alone: the path is resolved once and the revision goes
    /// back to F1.
    #[tokio::test]
    async fn a_drive_restore_keeps_the_file_id_it_resolved_first() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let patches: Arc<Mutex<Vec<String>>> = Arc::default();
        let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (seen, searched) = (Arc::clone(&patches), Arc::clone(&searches));
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (seen, searched) = (Arc::clone(&seen), Arc::clone(&searched));
                let patched = !seen.lock().unwrap().is_empty();
                async move {
                    let method = req.method().as_str().to_string();
                    let url = reqwest::Url::parse(&format!("http://h{}", req.uri())).unwrap();
                    // Read the body whole: a reply sent while the client is
                    // still writing the upload can reset the connection.
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16).await;
                    let body = String::from_utf8_lossy(&body.unwrap_or_default()).into_owned();
                    if method == "PATCH" {
                        let id = url.path().rsplit('/').next().unwrap_or("").to_string();
                        // The metadata part names no file: a rename made
                        // meanwhile by another client stays.
                        let sent_name = body.contains("\"name\"");
                        seen.lock()
                            .unwrap()
                            .push(format!("{id} name sent: {sent_name}"));
                        return axum::Json(serde_json::json!({ "id": id, "headRevisionId": "r3" }))
                            .into_response();
                    }
                    if url.query_pairs().any(|(k, v)| k == "alt" && v == "media") {
                        return "content of r1".into_response();
                    }
                    if let Some(answer) = drive_revisions_answer(&url, patched) {
                        return axum::Json(answer).into_response();
                    }
                    // The first search finds F1; F2 is there from then on.
                    let n = searched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let id = if n == 0 { "F1" } else { "F2" };
                    axum::Json(serde_json::json!({ "files": [
                        { "id": id, "name": "a.txt", "mimeType": "text/plain", "parents": ["root"] }
                    ]}))
                    .into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        provider
            .restore_version("/a.txt", "r1")
            .await
            .expect("restore");
        server.abort();
        assert_eq!(*patches.lock().unwrap(), ["F1 name sent: false"]);
    }

    /// A revision download wrote into the destination as the answer came:
    /// an answer cut midway left the user's file there truncated. It is
    /// written beside it and renamed over it only once whole.
    #[tokio::test]
    async fn a_cut_revision_download_leaves_the_destination_as_it_was() {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(axum::routing::any(
            |req: axum::extract::Request| async move {
                let url = reqwest::Url::parse(&format!("http://h{}", req.uri())).unwrap();
                if url.query_pairs().any(|(k, v)| k == "alt" && v == "media") {
                    // The first half goes out with the headers; the cut
                    // comes after, once the client is writing.
                    use futures_util::StreamExt;
                    let first = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>("the first half of r1")
                    });
                    let cut = futures_util::stream::once(async {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        Err(std::io::Error::other("connection cut"))
                    });
                    return axum::body::Body::from_stream(first.chain(cut)).into_response();
                }
                axum::Json(serde_json::json!({ "files": [
                    { "id": "F1", "name": "a.txt", "mimeType": "text/plain", "parents": ["root"] }
                ]}))
                .into_response()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("a.txt");
        std::fs::write(&destination, "the file the user kept").unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let result = provider
            .download_version("/a.txt", "r1", &destination.to_string_lossy())
            .await;
        server.abort();
        // Cut in the body, past the answer's headers: the write had begun.
        assert!(
            matches!(result, Err(ProviderError::TransferFailed(_))),
            "{result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "the file the user kept"
        );
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    /// A revision body answered 206 with a Content-Length that matches what
    /// it sent is still part of the revision: the download leaves the
    /// destination as it was, and the restore uploads nothing.
    #[tokio::test]
    async fn a_partial_revision_answer_is_neither_saved_nor_restored() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let writes: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&writes);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let log = Arc::clone(&log);
                async move {
                    let url = reqwest::Url::parse(&format!("http://h{}", req.uri())).unwrap();
                    if req.method() != axum::http::Method::GET {
                        log.lock().unwrap().push(format!("{} {}", req.method(), url.path()));
                    }
                    if url.query_pairs().any(|(k, v)| k == "alt" && v == "media") {
                        return (
                            axum::http::StatusCode::PARTIAL_CONTENT,
                            [("content-range", "bytes 0-3/20")],
                            "frag",
                        )
                            .into_response();
                    }
                    if url.path().ends_with("/files/F1") {
                        return axum::Json(serde_json::json!({
                            "headRevisionId": "r2", "modifiedTime": "2026-01-02T00:00:00Z", "size": "9"
                        }))
                        .into_response();
                    }
                    if url.path().ends_with("/revisions") {
                        return axum::Json(serde_json::json!({ "revisions": [
                            { "id": "r1", "modifiedTime": "2026-01-01T00:00:00Z", "size": "20" },
                            { "id": "r2", "modifiedTime": "2026-01-02T00:00:00Z", "size": "9" }
                        ]}))
                        .into_response();
                    }
                    axum::Json(serde_json::json!({ "files": [
                        { "id": "F1", "name": "a.txt", "mimeType": "text/plain", "parents": ["root"], "headRevisionId": "r2" }
                    ]}))
                    .into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("a.txt");
        std::fs::write(&destination, "the file the user kept").unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let downloaded = provider
            .download_version("/a.txt", "r1", &destination.to_string_lossy())
            .await;
        let restored = provider.restore_version("/a.txt", "r1").await;
        server.abort();
        for outcome in [&downloaded, &restored] {
            assert!(
                matches!(outcome, Err(ProviderError::TransferFailed(m)) if m.contains("not the whole version")),
                "{outcome:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "the file the user kept"
        );
        assert!(
            writes.lock().unwrap().is_empty(),
            "{:?}",
            writes.lock().unwrap()
        );
    }

    /// A resumable upload took any 308 as progress: a last chunk answered
    /// 308 with part of the bytes taken returned success with no revision
    /// committed. Only 200 or 201 completes it.
    #[tokio::test]
    async fn an_upload_whose_last_chunk_is_not_completed_fails() {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(axum::routing::any(
            |req: axum::extract::Request| async move {
                let host = req
                    .headers()
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let method = req.method().as_str().to_string();
                let path = req.uri().path().to_string();
                let _ = axum::body::to_bytes(req.into_body(), 16 << 20).await;
                if method == "PATCH" {
                    return ([("location", format!("http://{host}/session"))], "").into_response();
                }
                if method == "PUT" && path == "/session" {
                    return (
                        axum::http::StatusCode::PERMANENT_REDIRECT,
                        [("range", "bytes=0-1048575")],
                        "",
                    )
                        .into_response();
                }
                axum::http::StatusCode::NO_CONTENT.into_response()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![7u8; 6 << 20]).unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let result = provider
            .upload_into(
                &local.to_string_lossy(),
                "/big.bin",
                Some("F1".to_string()),
                None,
            )
            .await;
        server.abort();
        let error = result.expect_err("a 308 on the last chunk is no completed upload");
        assert!(error.to_string().contains("did not complete"), "{error}");
    }

    /// The session URL carries the upload id, a connection parameter: a
    /// chunk PUT that fails in transport reports the failure without it.
    #[tokio::test]
    async fn a_failed_chunk_put_does_not_report_the_session_url() {
        use axum::response::IntoResponse;
        // A port nothing listens on: the PUT to the session fails to connect.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = format!(
            "http://{}/session?upload_id=UPLOAD-SECRET-7",
            closed.local_addr().unwrap()
        );
        drop(closed);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let dead = dead.clone();
                async move {
                    let _ = axum::body::to_bytes(req.into_body(), 1 << 20).await;
                    ([("location", dead)], "").into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![7u8; 6 << 20]).unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let result = provider
            .upload_into(
                &local.to_string_lossy(),
                "/big.bin",
                Some("F1".to_string()),
                None,
            )
            .await;
        server.abort();
        let shown = format!("{:?}", result.expect_err("the session cannot be reached"));
        assert!(!shown.contains("UPLOAD-SECRET-7"), "{shown}");
        assert!(!shown.contains("/session"), "{shown}");
    }

    /// A 308 that names fewer bytes than were sent is a short
    /// acknowledgement, not a failure: the next chunk starts at the first
    /// byte Drive lacks, and the upload completes on its 200.
    #[tokio::test]
    async fn a_short_acknowledgement_resumes_at_the_byte_drive_lacks() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let ranges: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&ranges);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let host = req
                        .headers()
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let method = req.method().as_str().to_string();
                    let path = req.uri().path().to_string();
                    let range = req
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let _ = axum::body::to_bytes(req.into_body(), 16 << 20).await;
                    if method == "PATCH" {
                        return ([("location", format!("http://{host}/session"))], "")
                            .into_response();
                    }
                    if method == "PUT" && path == "/session" {
                        let mut seen = seen.lock().unwrap();
                        seen.push(range.unwrap_or_default());
                        if seen.len() == 1 {
                            return (
                                axum::http::StatusCode::PERMANENT_REDIRECT,
                                [("range", "bytes=0-1048575")],
                                "",
                            )
                                .into_response();
                        }
                        return axum::Json(serde_json::json!({ "id": "F1" })).into_response();
                    }
                    axum::http::StatusCode::NO_CONTENT.into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![7u8; 6 << 20]).unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let result = provider
            .upload_into(
                &local.to_string_lossy(),
                "/big.bin",
                Some("F1".to_string()),
                None,
            )
            .await;
        server.abort();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            *ranges.lock().unwrap(),
            ["bytes 0-6291455/6291456", "bytes 1048576-6291455/6291456"]
        );
    }

    /// A 200 to a chunk before the last one closes a session that holds only
    /// part of the file: the upload fails, and no further chunk is sent to
    /// the closed session.
    #[tokio::test]
    async fn a_session_answered_complete_before_its_last_chunk_fails_the_upload() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let puts: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&puts);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let host = req
                        .headers()
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let method = req.method().as_str().to_string();
                    let path = req.uri().path().to_string();
                    let range = req
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let _ = axum::body::to_bytes(req.into_body(), 32 << 20).await;
                    if method == "PATCH" {
                        return ([("location", format!("http://{host}/session"))], "")
                            .into_response();
                    }
                    if method == "PUT" && path == "/session" {
                        seen.lock().unwrap().push(range.unwrap_or_default());
                        return axum::Json(serde_json::json!({ "id": "F1" })).into_response();
                    }
                    axum::http::StatusCode::NO_CONTENT.into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, vec![7u8; 11 << 20]).unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".to_string());
        let result = provider
            .upload_into(
                &local.to_string_lossy(),
                "/big.bin",
                Some("F1".to_string()),
                None,
            )
            .await;
        server.abort();
        assert!(
            matches!(&result, Err(ProviderError::TransferFailed(m)) if m.contains("answered the upload complete")),
            "{result:?}"
        );
        assert_eq!(puts.lock().unwrap().len(), 1, "{:?}", puts.lock().unwrap());
    }

    /// Drive keeps `photos` beside `Photos` as two folders, and the exact
    /// name decides: `mkdir /photos` there creates it, where it answered
    /// AlreadyExists for `Photos`.
    #[tokio::test]
    async fn mkdir_beside_a_folder_of_another_case_creates_the_folder() {
        let (mut p, changes) = provider_on_drive(&[("PH", "Photos", "root")]).await;
        p.mkdir("/photos").await.expect("mkdir");
        assert_eq!(*changes.lock().unwrap(), ["POST /drive/v3/files"]);
    }

    /// The trash search ignores letter case too: after `rm /a.txt`, a
    /// permanent delete of `/a.txt` with only an `A.txt` in the trash deleted
    /// `A.txt` for good. Nothing of that exact name is there, so nothing is
    /// deleted.
    #[tokio::test]
    async fn a_permanent_delete_does_not_take_a_trashed_file_of_another_case() {
        let (mut p, changes) = provider_on_drive(&[("TA", "A.txt", "trash:root")]).await;
        assert!(!p.delete_permanent("/a.txt").await.expect("delete"));
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// The trash search went by name alone: with `/old/a.txt` and
    /// `/new/a.txt` both in the trash, a purge of `/new/a.txt` deleted
    /// `/old/a.txt` for good. It looks among the items trashed from the
    /// folder of the path.
    #[tokio::test]
    async fn a_permanent_delete_takes_the_trashed_file_of_its_own_folder() {
        let (mut p, changes) = provider_on_drive(&[
            ("O", "old", "root"),
            ("N", "new", "root"),
            ("TO", "a.txt", "trash:O"),
            ("TN", "a.txt", "trash:N"),
        ])
        .await;
        assert!(p.delete_permanent("/new/a.txt").await.expect("purge"));
        assert_eq!(*changes.lock().unwrap(), ["DELETE TN"]);
    }

    /// CodeRabbit CLI on #1745: Drive keeps a file and a folder of one name
    /// side by side, and `rmdir` trashed by name, so it could trash the file
    /// beside the empty folder it had checked. It trashes the folder, and
    /// the folder's id is the identity captured before. The folder purge
    /// deletes nothing from the trash, with or without that folder there:
    /// Drive's delete takes no precondition (Onda on #1745).
    #[tokio::test]
    async fn a_folder_removal_trashes_that_folder_only_and_never_purges_it() {
        // The file comes first in a name search; the folder's path is known
        // from the cache, as for a folder this session made.
        let (mut p, changes) =
            provider_on_drive(&[("N", "new", "root"), ("file:F", "x", "N"), ("D", "x", "N")]).await;
        for (path, id) in [("/new", "N"), ("/new/x", "D")] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        let captured = p
            .capture_dir_trash_identities(&["/new/x".to_string()])
            .await;
        assert!(
            matches!(captured.as_slice(), [Ok(Some(id))] if id == "D"),
            "{captured:?}"
        );
        p.rmdir("/new/x").await.expect("rmdir");
        let seen = changes.lock().unwrap().clone();
        assert!(
            seen.iter().any(|c| c.starts_with("D "))
                && !seen.iter().any(|c| c.starts_with("file:F")),
            "{seen:?}"
        );

        for trash in [
            &[
                ("N", "new", "root"),
                ("OLD", "x", "trash:N"),
                ("D", "x", "trash:N"),
            ][..],
            &[("N", "new", "root"), ("OLD", "x", "trash:N")][..],
        ] {
            let (mut p, changes) = provider_on_drive(trash).await;
            let outcome = p
                .delete_permanent_dir_with_identity("/new/x", Some("D"))
                .await;
            assert!(
                matches!(outcome, Err(ProviderError::NotSupported(_))),
                "{outcome:?}"
            );
            assert!(
                changes.lock().unwrap().is_empty(),
                "{:?}",
                changes.lock().unwrap()
            );
        }
    }

    /// CodeRabbit on #1745: with two folders of one name, the empty one `D`
    /// cached and a non-empty `OLD` first in a name search, the identity,
    /// the emptiness check and the trash all take `D`; `OLD` and its file
    /// are never touched.
    #[tokio::test]
    async fn a_folder_removal_checks_and_trashes_the_one_resolved_folder() {
        let (mut p, changes) = provider_on_drive(&[
            ("N", "new", "root"),
            ("OLD", "x", "N"),
            ("file:K", "keep.txt", "OLD"),
            ("D", "x", "N"),
        ])
        .await;
        for (path, id) in [("/new", "N"), ("/new/x", "D")] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        let captured = p
            .capture_dir_trash_identities(&["/new/x".to_string()])
            .await;
        assert!(
            matches!(captured.as_slice(), [Ok(Some(id))] if id == "D"),
            "{captured:?}"
        );
        p.rmdir("/new/x").await.expect("rmdir");
        let seen = changes.lock().unwrap().clone();
        assert!(
            seen.iter().any(|c| c.starts_with("D "))
                && !seen
                    .iter()
                    .any(|c| c.starts_with("OLD") || c.starts_with("file:K")),
            "{seen:?}"
        );
    }

    /// Onda on #1745: the identity of a folder this session made is the id
    /// its create answered with, checked by its own metadata, and the path
    /// resolves to it only after that check. Once that folder is not at the
    /// path, the identity is none, also when another folder of the name is
    /// there now; it is never looked up by name.
    #[tokio::test]
    async fn the_identity_of_a_created_folder_is_the_id_the_create_returned() {
        let (mut p, changes) = provider_on_drive(&[("N", "new", "root")]).await;
        p.folder_cache
            .insert("/new".to_string(), ("N".to_string(), 0));
        p.mkdir("/new/x").await.expect("mkdir");
        assert_eq!(
            p.created_folder_ids.get("/new/x").map(String::as_str),
            Some("CREATED")
        );
        // Kept apart from the path cache until its metadata is checked.
        assert!(
            !p.folder_cache.contains_key("/new/x"),
            "{:?}",
            p.folder_cache
        );
        assert!(changes
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("POST")));

        for tree in [
            &[
                ("N", "new", "root"),
                ("R", "x", "N"),
                ("C", "x", "ELSEWHERE"),
            ][..],
            &[("N", "new", "root"), ("R", "x", "N")][..],
            &[("N", "new", "root"), ("C", "x", "trash:N")][..],
        ] {
            let (mut p, _changes) =
                provider_on_drive(Box::leak(tree.to_vec().into_boxed_slice())).await;
            p.folder_cache
                .insert("/new".to_string(), ("N".to_string(), 0));
            p.created_folder_ids
                .insert("/new/x".to_string(), "C".to_string());
            let captured = p
                .capture_dir_trash_identities(&["/new/x".to_string()])
                .await;
            assert!(
                matches!(captured.as_slice(), [Ok(None)]),
                "{tree:?} {captured:?}"
            );
        }

        // `R`, another folder of the name, is first in a name search: after
        // the capture, a transfer resolves the path to `C` and the removal
        // trashes `C` only (CodeRabbit on #1745).
        let (mut p, changes) =
            provider_on_drive(&[("N", "new", "root"), ("R", "x", "N"), ("C", "x", "N")]).await;
        p.folder_cache
            .insert("/new".to_string(), ("N".to_string(), 0));
        p.created_folder_ids
            .insert("/new/x".to_string(), "C".to_string());
        let captured = p
            .capture_dir_trash_identities(&["/new/x".to_string()])
            .await;
        assert!(
            matches!(captured.as_slice(), [Ok(Some(id))] if id == "C"),
            "{captured:?}"
        );
        assert_eq!(p.resolve_path("/new/x").await.expect("resolve"), "C");
        assert_eq!(
            p.parent_folder_id(true, "new/x")
                .await
                .expect("upload parent"),
            "C"
        );
        p.rmdir_with_identity("/new/x", true, Some("C"))
            .await
            .expect("removal of the created folder");
        let seen = changes.lock().unwrap().clone();
        assert!(seen.len() == 1 && seen[0].starts_with("C "), "{seen:?}");
    }

    /// CodeRabbit on #1745: a removal tied to an identity captured before
    /// takes that folder only. Another folder of the name at the path by
    /// then (`D` was replaced by `R`) is never trashed, with or without its
    /// content; the folder that is still the captured one goes.
    #[tokio::test]
    async fn a_removal_by_identity_leaves_a_replaced_folder_alone() {
        for recursive in [false, true] {
            let (mut p, changes) =
                provider_on_drive(&[("N", "new", "root"), ("R", "x", "N")]).await;
            for (path, id) in [("/new", "N"), ("/new/x", "R")] {
                p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
            }
            let outcome = p.rmdir_with_identity("/new/x", recursive, Some("D")).await;
            assert!(
                matches!(outcome, Err(ProviderError::NotFound(_))),
                "recursive={recursive} {outcome:?}"
            );
            assert!(
                changes.lock().unwrap().is_empty(),
                "recursive={recursive} {:?}",
                changes.lock().unwrap()
            );

            let (mut p, changes) =
                provider_on_drive(&[("N", "new", "root"), ("D", "x", "N")]).await;
            for (path, id) in [("/new", "N"), ("/new/x", "D")] {
                p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
            }
            p.rmdir_with_identity("/new/x", recursive, Some("D"))
                .await
                .expect("still the captured folder");
            let seen = changes.lock().unwrap().clone();
            assert!(seen.len() == 1 && seen[0].starts_with("D "), "{seen:?}");
        }
    }

    /// CodeRabbit on #1745: the double answers a listing by parent, so the
    /// emptiness check is real: `D` lists empty, `OLD` lists `keep.txt`,
    /// and a non-empty `D` is refused with nothing changed.
    #[tokio::test]
    async fn a_folder_with_content_is_refused_by_rmdir_and_left_alone() {
        let (mut p, changes) = provider_on_drive(&[
            ("N", "new", "root"),
            ("OLD", "x", "N"),
            ("file:K", "keep.txt", "OLD"),
            ("D", "x", "N"),
        ])
        .await;
        let names: Vec<String> = p
            .list("/new")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["x", "x"], "{names:?}");
        let old = p.list_folder("OLD").await.unwrap();
        assert!(old.len() == 1 && old[0].name == "keep.txt", "{old:?}");
        assert!(p.list_folder("D").await.unwrap().is_empty());

        let (mut p, changes2) = provider_on_drive(&[
            ("N", "new", "root"),
            ("D", "x", "N"),
            ("file:K", "keep.txt", "D"),
        ])
        .await;
        let outcome = p.rmdir("/new/x").await;
        assert!(
            matches!(outcome, Err(ProviderError::DirectoryNotEmpty(_))),
            "{outcome:?}"
        );
        assert!(
            changes2.lock().unwrap().is_empty(),
            "{:?}",
            changes2.lock().unwrap()
        );
        assert!(changes.lock().unwrap().is_empty());
    }

    /// CodeRabbit on #1745: a cached id of a folder another client has since
    /// moved or renamed is checked against the item's own metadata before
    /// any change; the old path is vacant, so rmdir, the recursive removal
    /// and the identity capture find nothing and send no PATCH.
    #[tokio::test]
    async fn a_stale_cached_folder_id_is_never_changed() {
        for step in ["rmdir", "rmdir_recursive", "capture"] {
            let (mut p, changes) =
                provider_on_drive(&[("N", "new", "root"), ("MOVED", "y", "N")]).await;
            for (path, id) in [("/new", "N"), ("/new/x", "MOVED")] {
                p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
            }
            match step {
                "rmdir" => assert!(
                    matches!(p.rmdir("/new/x").await, Err(ProviderError::NotFound(_))),
                    "{step}"
                ),
                "rmdir_recursive" => assert!(
                    matches!(
                        p.rmdir_recursive("/new/x").await,
                        Err(ProviderError::NotFound(_))
                    ),
                    "{step}"
                ),
                _ => {
                    let captured = p
                        .capture_dir_trash_identities(&["/new/x".to_string()])
                        .await;
                    assert!(matches!(captured.as_slice(), [Ok(None)]), "{captured:?}");
                }
            }
            assert!(
                changes.lock().unwrap().is_empty(),
                "{step}: {:?}",
                changes.lock().unwrap()
            );
        }
    }

    /// CodeRabbit CLI on #1745: a folder at the top of My Drive is checked
    /// against the root's real id. A cached top-level folder another client
    /// moved into a subfolder, keeping its name, is never trashed there; one
    /// still at the top is removed.
    #[tokio::test]
    async fn a_cached_top_level_folder_moved_elsewhere_is_never_changed() {
        let (mut p, changes) = provider_on_drive(&[("N", "sub", "root"), ("A", "x", "N")]).await;
        p.folder_cache
            .insert("/x".to_string(), ("A".to_string(), 0));
        assert!(
            matches!(
                p.rmdir_recursive("/x").await,
                Err(ProviderError::NotFound(_))
            ),
            "moved"
        );
        assert!(
            changes.lock().unwrap().is_empty(),
            "{:?}",
            changes.lock().unwrap()
        );

        let (mut p, changes) = provider_on_drive(&[("A", "x", "root")]).await;
        p.folder_cache
            .insert("/x".to_string(), ("A".to_string(), 0));
        p.rmdir_recursive("/x").await.expect("still at the top");
        let seen = changes.lock().unwrap().clone();
        assert!(seen.len() == 1 && seen[0].starts_with("A "), "{seen:?}");
    }

    /// CodeRabbit on #1745: a cached folder whose grandparent another client
    /// moved keeps its name and its parent, and is still never changed: the
    /// check walks every folder from the root. The same chain left in place
    /// is removed.
    #[tokio::test]
    async fn a_cached_folder_under_a_moved_ancestor_is_never_changed() {
        let moved: &[(&str, &str, &str)] = &[
            ("O", "other", "root"),
            ("T", "team", "O"),
            ("D", "docs", "T"),
            ("A", "archive", "D"),
        ];
        let in_place: &[(&str, &str, &str)] = &[
            ("T", "team", "root"),
            ("D", "docs", "T"),
            ("A", "archive", "D"),
        ];
        for (files, expect_removed) in [(moved, false), (in_place, true)] {
            for recursive in [false, true] {
                let (mut p, changes) = provider_on_drive(files).await;
                for (path, id) in [
                    ("/team", "T"),
                    ("/team/docs", "D"),
                    ("/team/docs/archive", "A"),
                ] {
                    p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
                }
                let outcome = if recursive {
                    p.rmdir_recursive("/team/docs/archive").await
                } else {
                    p.rmdir("/team/docs/archive").await
                };
                let seen = changes.lock().unwrap().clone();
                if expect_removed {
                    assert!(outcome.is_ok(), "{outcome:?}");
                    assert!(seen.len() == 1 && seen[0].starts_with("A "), "{seen:?}");
                } else {
                    assert!(
                        matches!(outcome, Err(ProviderError::NotFound(_))),
                        "recursive={recursive} {outcome:?}"
                    );
                    assert!(seen.is_empty(), "recursive={recursive} {seen:?}");
                }
            }
        }
    }

    /// CodeRabbit on #1745: the recursive removal of the run's folder trashes
    /// that folder by the id checked and captured, never a live file of its
    /// name, and the folder purge deletes nothing: a live file and an older
    /// trashed folder of the name stay. With nothing
    /// cached and a file of the name first in a name search, the lookup
    /// among the folders of the parent still finds the folder, and that
    /// folder is the one trashed.
    #[tokio::test]
    async fn a_recursive_removal_trashes_the_checked_folder_only() {
        let (mut p, changes) = provider_on_drive(&[
            ("N", "new", "root"),
            ("file:F", "x", "N"),
            ("OLD", "x", "trash:N"),
            ("D", "x", "N"),
        ])
        .await;
        for (path, id) in [("/new", "N"), ("/new/x", "D")] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        let captured = p
            .capture_dir_trash_identities(&["/new/x".to_string()])
            .await;
        assert!(
            matches!(captured.as_slice(), [Ok(Some(id))] if id == "D"),
            "{captured:?}"
        );
        p.rmdir_recursive("/new/x").await.expect("removal");
        {
            let seen = changes.lock().unwrap().clone();
            assert!(seen.len() == 1 && seen[0].starts_with("D "), "{seen:?}");
        }
        // The folder stays in the trash: the purge sends nothing.
        let outcome = p
            .delete_permanent_dir_with_identity("/new/x", Some("D"))
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::NotSupported(_))),
            "{outcome:?}"
        );
        assert_eq!(changes.lock().unwrap().len(), 1);

        // A cold cache finds the folder among the folders of its parent, a
        // file of the name listed first notwithstanding, and removes the
        // folder a warm cache removes (CodeRabbit on #1745).
        let (mut p, changes) =
            provider_on_drive(&[("N", "new", "root"), ("file:F", "x", "N"), ("D", "x", "N")]).await;
        p.rmdir_recursive("/new/x")
            .await
            .expect("cold-cache removal");
        let seen = changes.lock().unwrap().clone();
        assert!(seen.len() == 1 && seen[0].starts_with("D "), "{seen:?}");
    }

    /// CodeRabbit on #1745: after `cd /team`, another client moved that
    /// folder under `/other` and made a new `/team`, both holding an
    /// `archive`. A relative removal of `archive` (and its identity capture)
    /// is refused and neither `archive` is touched; with the current folder
    /// still in place, its `archive` is the one removed.
    #[tokio::test]
    async fn a_relative_removal_after_cd_never_reaches_a_replacement_current_folder() {
        let moved: &[(&str, &str, &str)] = &[
            ("O", "other", "root"),
            ("T", "team", "O"),
            ("A", "archive", "T"),
            ("T2", "team", "root"),
            ("A2", "archive", "T2"),
        ];
        let in_place: &[(&str, &str, &str)] = &[("T", "team", "root"), ("A", "archive", "T")];
        for (files, expect_removed) in [(moved, false), (in_place, true)] {
            for step in ["rmdir", "rmdir_recursive", "capture"] {
                let (mut p, changes) = provider_on_drive(files).await;
                p.folder_cache
                    .insert("/team".to_string(), ("T".to_string(), 0));
                p.current_folder_id = "T".to_string();
                p.current_path = "/team".to_string();
                let outcome = match step {
                    "rmdir" => p.rmdir("archive").await,
                    "rmdir_recursive" => p.rmdir_recursive("archive").await,
                    _ => {
                        let captured = p
                            .capture_dir_trash_identities(&["archive".to_string()])
                            .await;
                        let expected = expect_removed.then_some("A");
                        assert!(
                            matches!(captured.as_slice(), [Ok(id)] if id.as_deref() == expected),
                            "{captured:?}"
                        );
                        assert!(changes.lock().unwrap().is_empty());
                        continue;
                    }
                };
                let seen = changes.lock().unwrap().clone();
                if expect_removed {
                    assert!(outcome.is_ok(), "{step}: {outcome:?}");
                    assert!(seen.len() == 1 && seen[0].starts_with("A "), "{seen:?}");
                } else {
                    assert!(
                        matches!(outcome, Err(ProviderError::NotFound(_))),
                        "{step}: {outcome:?}"
                    );
                    assert!(seen.is_empty(), "{step}: {seen:?}");
                }
            }
        }
    }

    /// CodeRabbit on #1745: the removal's walk cached a folder id found by
    /// name before its own metadata was checked. When that check failed
    /// (the folder moved right after the lookup, or the request did not
    /// answer), the id stayed cached and a later upload to the path went
    /// into the moved folder. Nothing is cached, and the next resolution
    /// looks the path up again.
    #[tokio::test]
    async fn a_folder_id_whose_metadata_check_failed_is_never_cached() {
        // The name search still finds `T` in the root; its own metadata
        // shows it moved under `O`.
        let (mut p, changes) = provider_on_drive(&[
            ("T", "team", "O"),
            ("T", "team", "root"),
            ("O", "other", "root"),
        ])
        .await;
        let outcome = p.rmdir_recursive("/team").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(
            !p.folder_cache.contains_key("/team"),
            "{:?}",
            p.folder_cache
        );
        assert!(changes.lock().unwrap().is_empty());

        // The name search finds `T`; the metadata request fails.
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&lookups);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let counted = Arc::clone(&counted);
                async move {
                    match req.uri().path() {
                        "/drive/v3/files/root" => {
                            axum::Json(serde_json::json!({ "id": "ROOT-ID" })).into_response()
                        }
                        "/drive/v3/files" => {
                            counted.fetch_add(1, Ordering::SeqCst);
                            axum::Json(serde_json::json!({ "files": [{
                                "id": "T", "name": "team",
                                "mimeType": DRIVE_FOLDER_MIME, "parents": ["ROOT-ID"],
                            }] }))
                            .into_response()
                        }
                        _ => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = test_provider();
        p.connected = true;
        p.api_origin_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("t".to_string());
        let outcome = p.rmdir_recursive("/team").await;
        assert!(
            outcome.is_err() && !matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(
            !p.folder_cache.contains_key("/team"),
            "{:?}",
            p.folder_cache
        );
        let before = lookups.load(Ordering::SeqCst);
        assert_eq!(p.resolve_path("/team").await.expect("resolve"), "T");
        assert_eq!(lookups.load(Ordering::SeqCst), before + 1);
    }

    /// CodeRabbit and Onda on #1745: Drive's delete has no precondition, so
    /// a folder the trash search found and another client restored before
    /// the delete would be deleted live, with its content, and a re-read
    /// just before only narrows that window. No folder is deleted from the
    /// trash, restored or still there, with or without an identity: it
    /// stays, and the reason is given.
    #[tokio::test]
    async fn a_folder_is_never_deleted_from_the_trash() {
        for identity in [Some("D"), None] {
            for tree in [
                &[("N", "new", "root"), ("D", "x", "N"), ("D", "x", "trash:N")][..],
                &[("N", "new", "root"), ("D", "x", "trash:N")][..],
            ] {
                let (mut p, changes) = provider_on_drive(tree).await;
                let outcome = p
                    .delete_permanent_dir_with_identity("/new/x", identity)
                    .await;
                assert!(
                    matches!(&outcome, Err(ProviderError::NotSupported(why)) if why.contains("Empty the trash from Google Drive")),
                    "{identity:?} {outcome:?}"
                );
                assert!(
                    changes.lock().unwrap().is_empty(),
                    "{identity:?} {:?}",
                    changes.lock().unwrap()
                );
            }
        }
    }

    /// CodeRabbit on #1745: `--test-root-prefix /team//data` made mkdir key
    /// the created id as `/team//data/run` while the removal walked
    /// `/team/data/run`, found a same-named sibling first and left the run's
    /// folder in place. Both spellings take one key: the run's folder is the
    /// one trashed and the sibling stays.
    #[tokio::test]
    async fn a_folder_made_through_a_repeated_separator_is_removed_by_its_id() {
        let (mut p, _) = provider_on_drive(&[("T", "team", "root"), ("DA", "data", "T")]).await;
        p.mkdir("/team//data/run").await.expect("mkdir");
        assert_eq!(
            p.created_folder_ids
                .get("/team/data/run")
                .map(String::as_str),
            Some("CREATED")
        );
        // Then another client adds a folder of the name, first in a search.
        let (other, changes) = provider_on_drive(&[
            ("T", "team", "root"),
            ("DA", "data", "T"),
            ("S", "run", "DA"),
            ("CREATED", "run", "DA"),
        ])
        .await;
        p.api_origin_override = other.api_origin_override.clone();
        let captured = p
            .capture_dir_trash_identities(&["/team//data/run".to_string()])
            .await;
        assert!(
            matches!(captured.as_slice(), [Ok(Some(id))] if id == "CREATED"),
            "{captured:?}"
        );
        p.rmdir_with_identity("/team/data/run", true, Some("CREATED"))
            .await
            .expect("removal of the run's folder");
        let seen = changes.lock().unwrap().clone();
        assert!(
            seen.len() == 1 && seen[0].starts_with("CREATED "),
            "{seen:?}"
        );
    }

    /// The benchmark purged its own `aeroftp-bench` folder by path. If
    /// another client restores that folder after the delete, the trash may
    /// still hold an older FILE of the name in the same parent, and the
    /// search by name and parent took it for good. A folder purge takes
    /// nothing at all: the file stays, and so does a trashed folder of the
    /// name.
    #[tokio::test]
    async fn a_folder_purge_never_takes_a_trashed_file_of_its_name() {
        for tree in [
            &[
                ("N", "new", "root"),
                ("B", "aeroftp-bench", "N"),
                ("file:T", "aeroftp-bench", "trash:N"),
            ][..],
            &[
                ("N", "new", "root"),
                ("file:T", "aeroftp-bench", "trash:N"),
                ("TB", "aeroftp-bench", "trash:N"),
            ][..],
        ] {
            let (mut p, changes) = provider_on_drive(tree).await;
            let outcome = p
                .delete_permanent_dir_with_identity("/new/aeroftp-bench", None)
                .await;
            assert!(
                matches!(outcome, Err(ProviderError::NotSupported(_))),
                "{outcome:?}"
            );
            assert!(
                changes.lock().unwrap().is_empty(),
                "{:?}",
                changes.lock().unwrap()
            );
        }
    }

    /// Drive keeps two trashed `a.txt` of one folder side by side, and the
    /// purge took the one modified last, which the trash cannot tell to be
    /// this path. It is refused, as Proton refuses it, and nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_two_trashed_files_of_one_name() {
        let (mut p, changes) = provider_on_drive(&[
            ("N", "new", "root"),
            ("T1", "a.txt", "trash:N"),
            ("T2", "a.txt", "trash:N"),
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

    /// The trash search read its first page only: with the two generations
    /// of `a.txt` on two pages, the first looked like the only one and was
    /// purged. Every page is read before the purge is decided.
    #[tokio::test]
    async fn a_permanent_delete_reads_every_trash_page_before_it_decides() {
        let (mut p, changes) = provider_on_drive_paged(
            &[
                ("N", "new", "root"),
                ("T1", "a.txt", "trash:N"),
                ("T2", "a.txt", "trash:N"),
            ],
            1,
        )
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

    /// The folder cache keeps each spelling a lookup used, so a folder whose
    /// case changed sat there as `/Projects` and `/projects`. A move of
    /// `/Projects` forgot only that spelling, and `put /projects/sub/x` went
    /// on into the moved folder. Every capitalization is forgotten; a
    /// sibling sharing the prefix stays.
    #[tokio::test]
    async fn a_move_forgets_the_folder_under_every_capitalization() {
        let (mut p, _) = provider_on_drive(&[("P", "Projects", "root")]).await;
        for (path, id) in [
            ("/Projects", "P"),
            ("/projects", "P"),
            ("/projects/sub", "SUB"),
            ("/projectsx", "X"),
        ] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        p.rename("/Projects", "/Archive").await.expect("rename");
        let mut cached: Vec<&str> = p.folder_cache.keys().map(String::as_str).collect();
        cached.sort();
        assert_eq!(cached, ["/projectsx"]);
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`, the AeroCrypt marker publish). Setting the old file
    /// aside left a moment with no file at the name, so these callers refused
    /// on Drive. Drive can do it in one step: the new content becomes a new
    /// revision of the file already there (an upload by its id), and the
    /// staged file is then trashed. No rename, nothing set aside.
    #[tokio::test]
    async fn replace_uploads_the_new_content_as_a_revision_of_the_old_file() {
        let (mut p, patches) =
            provider_on_drive(&[("OLD", "a.txt", "root"), ("NEW", "a.txt.tmp", "root")]).await;
        assert!(p.supports_atomic_replace().await.unwrap());
        p.replace("/a.txt.tmp", "/a.txt").await.expect("replace");
        let patches = patches.lock().unwrap().clone();
        assert_eq!(patches.len(), 2, "{patches:?}");
        assert!(patches[0].starts_with("OLD "), "{patches:?}");
        assert!(patches[0].contains("content of NEW"), "{patches:?}");
        assert_eq!(patches[1], r#"NEW {"trashed":true}"#);
    }

    /// A replace puts one file in place of another. Onto a folder it set the
    /// whole folder aside and trashed it, contents and all, to leave a file
    /// under its name; a folder onto a file did the reverse. Both are refused
    /// before any change.
    #[tokio::test]
    async fn a_replace_across_file_and_folder_is_refused_before_any_change() {
        let (mut p, patches) =
            provider_on_drive(&[("DIR", "a", "root"), ("NEW", "b.txt", "root")]).await;
        for (from, to) in [("/b.txt", "/a"), ("/a", "/b.txt")] {
            let outcome = p.replace(from, to).await;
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

    /// After `cd /docs`: `/x` and `x` name different folders, `/x` the
    /// root's and `x` the current one's, and a longer path follows the same
    /// rule. Resolved from the cache alone, so no request is made.
    #[tokio::test]
    async fn absolute_paths_resolve_from_the_root_and_relative_ones_from_the_current_folder() {
        let mut p = test_provider();
        for (path, id) in [
            ("/docs", "DOCS"),
            ("/docs/sub", "DOCS_SUB"),
            ("/sub", "ROOT_SUB"),
        ] {
            p.folder_cache.insert(path.to_string(), (id.to_string(), 0));
        }
        p.current_folder_id = "DOCS".to_string();
        p.current_path = "/docs".to_string();

        assert_eq!(p.parent_folder_id(true, "").await.unwrap(), "root");
        assert_eq!(p.parent_folder_id(false, "").await.unwrap(), "DOCS");
        assert_eq!(p.parent_folder_id(true, "sub").await.unwrap(), "ROOT_SUB");
        assert_eq!(p.parent_folder_id(false, "sub").await.unwrap(), "DOCS_SUB");
    }

    fn make_file(
        id: &str,
        name: &str,
        mime: &str,
        size: Option<&str>,
        is_starred: bool,
    ) -> DriveFile {
        DriveFile {
            id: id.to_string(),
            name: name.to_string(),
            mime_type: mime.to_string(),
            size: size.map(|s| s.to_string()),
            modified_time: Some("2026-01-01T10:00:00Z".to_string()),
            parents: Vec::new(),
            trashed: false,
            starred: is_starred,
            description: None,
            properties: None,
            md5_checksum: None,
            sha1_checksum: None,
            sha256_checksum: None,
        }
    }

    #[test]
    fn workspace_export_info_maps_native_google_types() {
        let (mime, ext) =
            GoogleDriveProvider::workspace_export_info("application/vnd.google-apps.document")
                .unwrap();
        assert!(mime.contains("wordprocessingml"));
        assert_eq!(ext, ".docx");

        let (_, ext) =
            GoogleDriveProvider::workspace_export_info("application/vnd.google-apps.spreadsheet")
                .unwrap();
        assert_eq!(ext, ".xlsx");

        let (_, ext) =
            GoogleDriveProvider::workspace_export_info("application/vnd.google-apps.presentation")
                .unwrap();
        assert_eq!(ext, ".pptx");

        let (mime, ext) =
            GoogleDriveProvider::workspace_export_info("application/vnd.google-apps.drawing")
                .unwrap();
        assert_eq!(mime, "application/pdf");
        assert_eq!(ext, ".pdf");

        // non-workspace MIME returns None
        assert!(GoogleDriveProvider::workspace_export_info("image/png").is_none());
        assert!(GoogleDriveProvider::workspace_export_info("").is_none());
    }

    #[test]
    fn to_remote_entry_detects_folder_and_builds_path() {
        let p = test_provider();
        let folder = make_file(
            "folder-1",
            "Photos",
            "application/vnd.google-apps.folder",
            None,
            false,
        );
        let entry = p.to_remote_entry(&folder, "/");
        assert!(entry.is_dir);
        assert_eq!(entry.path, "/Photos");
        assert_eq!(entry.size, 0);
        assert_eq!(entry.metadata.get("id").unwrap(), "folder-1");
    }

    #[test]
    fn is_drive_folder_only_accepts_folder_mime_type() {
        let folder = make_file(
            "folder-1",
            "aeroftp-bench",
            "application/vnd.google-apps.folder",
            None,
            false,
        );
        let file = make_file(
            "file-1",
            "aeroftp-bench",
            "application/octet-stream",
            Some("42"),
            false,
        );
        let doc = make_file(
            "doc-1",
            "aeroftp-bench",
            "application/vnd.google-apps.document",
            None,
            false,
        );

        assert!(is_drive_folder(&folder));
        assert!(!is_drive_folder(&file));
        assert!(!is_drive_folder(&doc));
    }

    #[test]
    fn to_remote_entry_parses_size_and_nested_path() {
        let p = test_provider();
        let file = make_file("f1", "report.pdf", "application/pdf", Some("12345"), false);
        let entry = p.to_remote_entry(&file, "/docs");
        assert!(!entry.is_dir);
        assert_eq!(entry.size, 12345);
        assert_eq!(entry.path, "/docs/report.pdf");
        assert_eq!(entry.name, "report.pdf");
        // non-workspace files don't get export metadata
        assert!(!entry.metadata.contains_key("isWorkspaceFile"));
    }

    #[test]
    fn to_remote_entry_marks_starred_and_workspace_files() {
        let p = test_provider();
        let doc = make_file(
            "doc-1",
            "Contract",
            "application/vnd.google-apps.document",
            None,
            true,
        );
        let entry = p.to_remote_entry(&doc, "/");
        assert!(entry.metadata.get("starred").map(|s| s.as_str()) == Some("true"));
        assert!(entry.metadata.contains_key("isWorkspaceFile"));
        assert_eq!(entry.metadata.get("exportExtension").unwrap(), ".docx");
    }

    #[test]
    fn to_remote_entry_ignores_bad_size_and_defaults_to_zero() {
        let p = test_provider();
        let file = make_file(
            "bad-size",
            "weird.bin",
            "application/octet-stream",
            Some("not-a-number"),
            false,
        );
        let entry = p.to_remote_entry(&file, "/");
        assert_eq!(entry.size, 0);
    }

    // T-DEBT-05 S1-T02b: Drive Retry-After detection.

    #[test]
    fn drive_is_rate_limited_recognises_429() {
        assert!(drive_is_rate_limited(429, ""));
        assert!(drive_is_rate_limited(429, "anything"));
    }

    #[test]
    fn drive_is_rate_limited_recognises_403_with_rate_limit_reasons() {
        let body_user = r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
        let body_proj = r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#;
        assert!(drive_is_rate_limited(403, body_user));
        assert!(drive_is_rate_limited(403, body_proj));
    }

    #[test]
    fn drive_is_rate_limited_rejects_403_with_other_reasons() {
        let body = r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#;
        assert!(!drive_is_rate_limited(403, body));
        assert!(!drive_is_rate_limited(403, ""));
    }

    #[test]
    fn drive_is_rate_limited_rejects_non_throttle_status() {
        assert!(!drive_is_rate_limited(500, ""));
        assert!(!drive_is_rate_limited(404, "rateLimitExceeded"));
        assert!(!drive_is_rate_limited(200, "rateLimitExceeded"));
    }

    #[test]
    fn drive_retry_marker_tail_emits_marker_on_429_with_header() {
        let tail = drive_retry_marker_tail(429, "", Some("30")).expect("rate-limited + valid hint");
        assert!(tail.contains("retry-after-secs=30"));
    }

    #[test]
    fn drive_retry_marker_tail_emits_marker_on_403_rate_limit_with_header() {
        let body = r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
        let tail = drive_retry_marker_tail(403, body, Some("45")).expect("403 rate-limit + hint");
        assert!(tail.contains("retry-after-secs=45"));
    }

    #[test]
    fn drive_retry_marker_tail_returns_none_when_not_rate_limited() {
        // 500 with Retry-After is NOT a throttle signal for Drive: we treat
        // generic 5xx as non-congestion, so no marker even if header present.
        assert_eq!(
            drive_retry_marker_tail(500, "server error", Some("30")),
            None
        );
    }

    #[test]
    fn drive_retry_marker_tail_returns_none_without_header() {
        // 429 without Retry-After: marker absent → executor falls back to
        // default cooldown via parse_embedded_retry_after returning None.
        assert_eq!(drive_retry_marker_tail(429, "", None), None);
        assert_eq!(drive_retry_marker_tail(429, "", Some("")), None);
        assert_eq!(drive_retry_marker_tail(429, "", Some("not-a-number")), None);
    }

    // ---------------------------------------------------------------------
    // S2-T01 multipart trait wiring
    // ---------------------------------------------------------------------

    #[test]
    fn multipart_meta_roundtrip_preserves_session_url_total_and_part() {
        let meta = GDriveMultipartMeta {
            url: "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=AB42x".to_string(),
            total: 524_288_000,
            part: 8_323_073,
        };
        let encoded = meta.encode();
        let decoded = GDriveMultipartMeta::decode(&encoded).expect("decode");
        assert_eq!(decoded, meta);
    }

    /// A double of a resumable session: each PUT is answered with the next
    /// (status, Range) in `answers`.
    async fn drive_session_double(
        answers: Vec<(u16, Option<&'static str>)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::response::IntoResponse;
        let answers = std::sync::Arc::new(std::sync::Mutex::new(
            answers
                .into_iter()
                .collect::<std::collections::VecDeque<_>>(),
        ));
        let app = axum::Router::new().fallback(axum::routing::put(move || {
            let answers = answers.clone();
            async move {
                let (status, range) = answers
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("one answer per PUT");
                let mut response = axum::http::StatusCode::from_u16(status)
                    .unwrap()
                    .into_response();
                if let Some(range) = range {
                    response
                        .headers_mut()
                        .insert("range", axum::http::HeaderValue::from_static(range));
                }
                response
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (format!("http://{addr}/session"), server)
    }

    fn drive_handle(url: &str, total: u64, part: u64) -> super::MultipartHandle {
        super::MultipartHandle {
            upload_id: GDriveMultipartMeta {
                url: url.to_string(),
                total,
                part,
            }
            .encode(),
            remote_path: "/big.bin".to_string(),
        }
    }

    /// A part Drive answered 308 for without taking all of it, and a last
    /// part answered 308 (the session still open), are failures: before,
    /// any 308 was a part taken, and the complete step only counted parts.
    #[tokio::test]
    async fn a_drive_part_drive_did_not_take_whole_is_a_failure() {
        for (part_number, answer) in [
            (1, (308, Some("bytes=0-99"))),
            (1, (308, None)),
            (2, (308, Some("bytes=0-399"))),
            (1, (200, None)),
        ] {
            let (url, server) = drive_session_double(vec![answer]).await;
            let mut provider = test_provider();
            provider.connected = true;
            let handle = drive_handle(&url, 400, 200);
            let outcome = provider
                .upload_part(&handle, part_number, vec![7u8; 200])
                .await;
            server.abort();
            assert!(
                matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("upload it again")),
                "part {part_number} answered {answer:?}: {outcome:?}"
            );
        }
    }

    /// The parts Drive took whole: a 308 with the range up to the part's
    /// end, then the last part's 200, whose receipt the complete step needs.
    #[tokio::test]
    async fn a_drive_upload_completes_only_after_drive_closed_it() {
        let (url, server) =
            drive_session_double(vec![(308, Some("bytes=0-199")), (200, None)]).await;
        let mut provider = test_provider();
        provider.connected = true;
        let handle = drive_handle(&url, 400, 200);
        let first = provider
            .upload_part(&handle, 1, vec![1u8; 200])
            .await
            .expect("part 1");
        let last = provider
            .upload_part(&handle, 2, vec![2u8; 200])
            .await
            .expect("part 2");
        server.abort();
        provider
            .complete_multipart_upload(handle.clone(), vec![first.clone(), last])
            .await
            .expect("closed by its last part");
        let open = super::UploadedPart {
            part_number: 2,
            etag: String::new(),
        };
        let outcome = provider
            .complete_multipart_upload(handle, vec![first, open])
            .await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("did not complete")),
            "{outcome:?}"
        );
    }

    #[test]
    fn multipart_meta_decode_rejects_garbage() {
        let err = GDriveMultipartMeta::decode("not json").unwrap_err();
        assert!(matches!(err, ProviderError::Other(_)));
    }

    #[test]
    fn runner_part_size_returns_constant_chunk_size_for_nonzero_total() {
        // The runner uses `preferred_chunk_size` verbatim, so the helper
        // mirrors `GDRIVE_MULTIPART_PART_SIZE` for any non-zero total.
        // Zero is the sentinel for an empty file (rejected at the trait
        // boundary before the runner ever sees it).
        assert_eq!(runner_part_size(0), 0);
        for &total in &[
            1u64,
            GDRIVE_MULTIPART_PART_SIZE - 1,
            GDRIVE_MULTIPART_PART_SIZE,
            GDRIVE_MULTIPART_PART_SIZE + 1,
            500 * 1024 * 1024,
            10 * 1024 * 1024 * 1024,
        ] {
            assert_eq!(runner_part_size(total), GDRIVE_MULTIPART_PART_SIZE);
        }
    }

    #[test]
    fn content_range_math_for_500_mib_with_8mib_chunks_covers_file_exactly() {
        // With the runner forwarding `preferred_chunk_size = 8 MiB` verbatim,
        // a 500 MiB upload fans into 63 parts: 62 full 8 MiB chunks + a
        // final 4 MiB tail. Walk every part: offsets monotone, last byte
        // covered, each non-final chunk is 256 KiB-aligned (Drive's API
        // contract).
        let total: u64 = 500 * 1024 * 1024;
        let part = GDRIVE_MULTIPART_PART_SIZE;
        let parts = total.div_ceil(part);
        assert_eq!(parts, 63);
        let mut last_end: i128 = -1;
        for pn in 1..=parts {
            let offset = (pn - 1) * part;
            let len = part.min(total - offset);
            let end = offset + len - 1;
            // Non-final parts must be 256 KiB-aligned for Drive's
            // resumable session.
            if pn < parts {
                assert_eq!(len % (256 * 1024), 0, "part {pn} not 256-KiB aligned");
            }
            assert!(offset as i128 > last_end);
            last_end = end as i128;
        }
        assert_eq!(last_end as u64, total - 1);
    }

    // ── KE-B2 per-backend Google Drive knob tests (non-AIMD subset) ────

    /// KE-B2.3: setter toggles the flag; default false preserves the
    /// legacy My-Drive-only copy semantics.
    #[test]
    fn set_cross_account_copy_toggles_flag() {
        let mut p = test_provider();
        assert!(!p.cross_account_copy);
        p.set_cross_account_copy(true);
        assert!(p.cross_account_copy);
        p.set_cross_account_copy(false);
        assert!(!p.cross_account_copy);
    }

    /// KE-B2.4: setter toggles the flag and `acknowledge_abuse_suffix`
    /// reflects the current state. Default false produces an empty
    /// suffix so existing `alt=media` URLs are unchanged.
    #[test]
    fn set_acknowledge_abuse_toggles_url_suffix() {
        let mut p = test_provider();
        assert!(!p.acknowledge_abuse);
        assert_eq!(p.acknowledge_abuse_suffix(), "");

        p.set_acknowledge_abuse(true);
        assert!(p.acknowledge_abuse);
        assert_eq!(p.acknowledge_abuse_suffix(), "&acknowledgeAbuse=true");

        p.set_acknowledge_abuse(false);
        assert_eq!(p.acknowledge_abuse_suffix(), "");
    }

    /// Drive lists revisions oldest first with the head among them; the
    /// versions dialog reads row 0 as the current one.
    #[test]
    fn drive_revisions_come_back_head_first_then_newest_first() {
        let body = r#"{"revisions":[
            {"id":"r1","modifiedTime":"2026-11-16T15:00:00.000Z","size":"8"},
            {"id":"r2","modifiedTime":"2026-11-16T15:01:00.000Z","size":"12"},
            {"id":"r3","modifiedTime":"2026-11-16T15:02:00.000Z","size":"16",
             "lastModifyingUser":{"displayName":"Ale"}}
        ]}"#;
        let versions = in_dialog_order(body, Some(head("r3"))).expect("parse");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["r3", "r2", "r1"]);
        // The head is told by its id, not by its time.
        let versions = in_dialog_order(body, Some(head("r2"))).expect("parse");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["r2", "r3", "r1"]);
        assert_eq!(versions[0].size, 12);
        assert_eq!(versions[1].modified_by.as_deref(), Some("Ale"));
    }

    /// Through `list_versions`: a head the revisions list does not hold is
    /// row 0 with the size and time the file's own metadata gives, which the
    /// double answers only when the request names those fields.
    #[tokio::test]
    async fn a_drive_head_uploaded_after_the_list_is_row_0_with_its_own_size_and_time() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
                let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                let fields = url
                    .query_pairs()
                    .find(|(k, _)| k == "fields")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                match url.path() {
                    "/drive/v3/files" => axum::Json(serde_json::json!({
                        "files": [{"id": "F1", "name": "f.txt", "mimeType": "text/plain"}]
                    }))
                    .into_response(),
                    "/drive/v3/files/F1/revisions" => axum::Json(serde_json::json!({
                        "revisions": [
                            {"id": "r1", "modifiedTime": "2026-11-16T15:00:00.000Z", "size": "8"},
                            {"id": "r2", "modifiedTime": "2026-11-16T15:01:00.000Z", "size": "12"}
                        ]
                    }))
                    .into_response(),
                    "/drive/v3/files/F1" => {
                        let mut head = serde_json::Map::new();
                        for (field, value) in [
                            ("headRevisionId", "r3"),
                            ("modifiedTime", "2026-11-16T15:02:00.000Z"),
                            ("size", "16"),
                        ] {
                            if fields.split(',').any(|f| f == field) {
                                head.insert(field.to_string(), serde_json::json!(value));
                            }
                        }
                        axum::Json(serde_json::Value::Object(head)).into_response()
                    }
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
        let versions = provider.list_versions("f.txt").await.expect("versions");
        server.abort();
        let rows: Vec<(&str, u64, Option<&str>)> = versions
            .iter()
            .map(|v| (v.id.as_str(), v.size, v.modified.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("r3", 16, Some("2026-11-16T15:02:00.000Z")),
                ("r2", 12, Some("2026-11-16T15:01:00.000Z")),
                ("r1", 8, Some("2026-11-16T15:00:00.000Z"))
            ]
        );
    }

    /// A Drive double for f.txt (file F1, head r3): its revisions come in two
    /// pages, the second only for the first page's token; with `stalled`
    /// every page names the same token. Each request is recorded as
    /// "{method} {path}".
    async fn drive_revisions_double(
        pages: RevisionPages,
    ) -> (
        GoogleDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::response::IntoResponse;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = log.clone();
                async move {
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    log.lock().unwrap().push(format!("{method} {}", url.path()));
                    let query = |name: &str| {
                        url.query_pairs()
                            .find(|(k, _)| k == name)
                            .map(|(_, v)| v.into_owned())
                    };
                    if method != axum::http::Method::GET {
                        return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                    }
                    match url.path() {
                        "/drive/v3/files" => axum::Json(serde_json::json!({
                            "files": [{"id": "F1", "name": "f.txt", "mimeType": "text/plain"}]
                        }))
                        .into_response(),
                        "/drive/v3/files/F1/revisions" => {
                            let fields = query("fields").unwrap_or_default();
                            assert!(fields.contains("nextPageToken"), "{fields}");
                            let page = if pages == RevisionPages::Stalled {
                                serde_json::json!({"revisions": [], "nextPageToken": "same"})
                            } else if pages == RevisionPages::Endless {
                                // A new token on every page, forever.
                                let n: u64 = query("pageToken")
                                    .and_then(|t| t.parse().ok())
                                    .unwrap_or(0);
                                serde_json::json!({"revisions": [
                                    {"id": format!("e{n}"), "modifiedTime": "2026-11-16T15:00:00.000Z", "size": "8"}
                                ], "nextPageToken": (n + 1).to_string()})
                            } else if query("pageToken").as_deref() == Some("p 2") {
                                serde_json::json!({"revisions": [
                                    {"id": "r2", "modifiedTime": "2026-11-16T15:01:00.000Z", "size": "12"},
                                    {"id": "r3", "modifiedTime": "2026-11-16T15:02:00.000Z", "size": "16"}
                                ]})
                            } else {
                                serde_json::json!({"revisions": [
                                    {"id": "r1", "modifiedTime": "2026-11-16T15:00:00.000Z", "size": "8"}
                                ], "nextPageToken": "p 2"})
                            };
                            axum::Json(page).into_response()
                        }
                        "/drive/v3/files/F1" => axum::Json(serde_json::json!({
                            "headRevisionId": "r3",
                            "modifiedTime": "2026-11-16T15:02:00.000Z",
                            "size": "16"
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("t".to_string());
        (provider, seen, server)
    }

    /// How the revisions double pages its answer.
    #[derive(Clone, Copy, PartialEq)]
    enum RevisionPages {
        /// Two pages, then the end.
        Two,
        /// The same token on every page.
        Stalled,
        /// A new token on every page, without end.
        Endless,
    }

    /// A listing whose every page names a new token ends at the page limit,
    /// the last page read being the limit itself: before, it ran as long
    /// as the server kept answering.
    #[tokio::test]
    async fn an_endless_drive_revisions_listing_ends_at_the_page_limit() {
        let (mut provider, seen, server) = drive_revisions_double(RevisionPages::Endless).await;
        let outcome = provider.list_versions("f.txt").await;
        server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("200 pages")),
            "{outcome:?}"
        );
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.ends_with("/revisions"))
            .count();
        assert_eq!(pages, super::super::VERSION_LISTING_MAX_PAGES);
    }

    /// Every page of `revisions.list` is read: before, only the first one
    /// was, and a revision past it was not shown at all.
    #[tokio::test]
    async fn drive_versions_are_read_from_every_revisions_page() {
        let (mut provider, _, server) = drive_revisions_double(RevisionPages::Two).await;
        let versions = provider.list_versions("f.txt").await.expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["r3", "r2", "r1"]);
        let (mut provider, _, stalled_server) =
            drive_revisions_double(RevisionPages::Stalled).await;
        let outcome = provider.list_versions("f.txt").await;
        server.abort();
        stalled_server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::ParseError(m)) if m.contains("did not advance")),
            "{outcome:?}"
        );
    }

    /// The head revision is the file itself: its restore is refused before
    /// the revision is fetched or anything is sent, where before it was
    /// uploaded again as a new revision.
    #[tokio::test]
    async fn a_drive_restore_of_the_head_revision_is_refused_before_any_transfer() {
        let (mut provider, seen, server) = drive_revisions_double(RevisionPages::Two).await;
        let outcome = provider.restore_version("f.txt", "r3").await;
        server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::NotSupported(m)) if m.contains("already the current")),
            "{outcome:?}"
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .all(|r| !r.contains("/revisions/") && r.starts_with("GET ")),
            "{seen:?}"
        );
    }

    /// One page `body` in the dialog's order, with `head` as the file names it.
    fn in_dialog_order(
        body: &str,
        head: Option<super::super::FileVersion>,
    ) -> Result<Vec<super::super::FileVersion>, super::ProviderError> {
        let (versions, _) = super::revision_page(body)?;
        super::revisions_in_dialog_order(versions, head)
    }

    /// The head revision as the file's metadata names it (id only: a listed
    /// head keeps its own row).
    fn head(id: &str) -> super::super::FileVersion {
        super::super::FileVersion {
            id: id.to_string(),
            modified: None,
            size: 0,
            modified_by: None,
            deleted: false,
        }
    }

    /// A revision uploaded after the list was read is the head the list does
    /// not hold: it is row 0, with the file's own size and time, and the
    /// listed revisions all follow as past ones.
    #[test]
    fn a_drive_head_the_list_does_not_hold_is_still_row_0() {
        let body = r#"{"revisions":[
            {"id":"r1","modifiedTime":"2026-11-16T15:00:00.000Z","size":"8"},
            {"id":"r2","modifiedTime":"2026-11-16T15:01:00.000Z","size":"12"}
        ]}"#;
        let r3 = super::super::FileVersion {
            id: "r3".to_string(),
            modified: Some("2026-11-16T15:02:00.000Z".to_string()),
            size: 16,
            modified_by: None,
            deleted: false,
        };
        let versions = in_dialog_order(body, Some(r3)).expect("parse");
        let rows: Vec<(&str, u64)> = versions.iter().map(|v| (v.id.as_str(), v.size)).collect();
        assert_eq!(rows, [("r3", 16), ("r2", 12), ("r1", 8)]);
        // A file with no head revision named: no row is made up as current,
        // and none is labelled current by its place (r2 is not the head
        // because it is the newest listed); the list is refused.
        let refused = in_dialog_order(body, None);
        assert!(
            matches!(&refused, Err(super::ProviderError::ServerError(m)) if m == super::super::CURRENT_VERSION_UNKNOWN),
            "{refused:?}"
        );
    }

    /// A Stop pressed while the copy still looks things up sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.starts_with("POST") {
                fixture::reply(200, r#"{"id":"C"}"#)
            } else {
                fixture::reply(
                    200,
                    r#"{"files":[{"id":"F","name":"a.txt","mimeType":"text/plain"}]}"#,
                )
            }
        })
        .await;
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_origin_override = Some(base);
        provider.test_access_token = Some("t".into());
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
