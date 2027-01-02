//! Infomaniak kDrive Storage Provider
//!
//! Implements StorageProvider for Infomaniak kDrive using the REST API.
//! Uses API Token (Bearer) for authentication: no OAuth2 flow needed.
//!
//! API Base: https://api.infomaniak.com
//! Rate limit: 60 requests/minute
//! Upload: one POST up to 64 MiB, an upload session in chunks above it
//! Pagination: cursor-based (has_more + cursor)

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::info;

use super::{
    sanitize_api_error, send_with_retry, FileVersion, HttpRetryConfig, KDriveConfig,
    MultipartHandle, ProviderError, ProviderTransferExecutorKind, ProviderType, RemoteEntry,
    ShareLinkCapabilities, ShareLinkInfo, ShareLinkOptions, ShareLinkResult, StorageInfo,
    StorageProvider, TransferOptimizationHints, UploadedPart,
};
use crate::transfer_multipart::PartBody;

const API_BASE: &str = "https://api.infomaniak.com";

fn kdrive_log(msg: &str) {
    info!("[KDRIVE] {}", msg);
}

// ─── API Response Types ──────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    result: Option<String>,
    data: Option<T>,
    error: Option<ApiError>,
}

/// Turns a failed kDrive API call into an error. A refusal for lack of
/// permission (403, or an error code such as `permission_denied` or
/// `upload_destination_not_writable_error`, which kDrive also sends with a 400)
/// becomes `PermissionDenied` with kDrive's own description, so it reads as a
/// refusal instead of a server fault and is not retried as one. Everything else
/// stays a `ServerError` with the sanitized body, as before.
fn api_failure(context: &str, status: Option<reqwest::StatusCode>, body: &str) -> ProviderError {
    let error = serde_json::from_str::<ApiResponse<serde_json::Value>>(body)
        .ok()
        .and_then(|r| r.error);
    let code = error
        .as_ref()
        .and_then(|e| e.code.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    let status_part = status.map(|s| format!(" ({s})")).unwrap_or_default();
    let refused = status.map(|s| s.as_u16() == 403).unwrap_or(false)
        || code.contains("permission")
        || code.contains("not_writable")
        || code == "forbidden";
    if refused {
        let why = error
            .and_then(|e| e.description)
            .map(|d| sanitize_api_error(&d))
            .unwrap_or_else(|| sanitize_api_error(body));
        return ProviderError::PermissionDenied(format!("{context}{status_part}: {why}"));
    }
    ProviderError::ServerError(format!(
        "{context}{status_part}: {}",
        sanitize_api_error(body)
    ))
}

/// Whether `body` is an error of kDrive's, which can come with a 2xx too.
fn says_error(body: &str) -> bool {
    serde_json::from_str::<ApiResponse<serde_json::Value>>(body)
        .is_ok_and(|a| a.error.is_some() || a.result.as_deref() == Some("error"))
}

/// kDrive's error code when it is a short token of letters, digits and
/// underscores. Anything else, a description included, stays out of errors
/// and logs: a refusal can echo the session URL, and the token is in that path.
fn session_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<ApiResponse<serde_json::Value>>(body)
        .ok()
        .and_then(|response| response.error)
        .and_then(|error| error.code)
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 64
                && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// A session error that names the status and, when kDrive sent one, the
/// error code. The body stays out.
fn session_failure(context: &str, status: reqwest::StatusCode, body: &str) -> ProviderError {
    let code = session_error_code(body);
    let code_l = code.as_deref().unwrap_or("").to_ascii_lowercase();
    let refused = status.as_u16() == 403
        || code_l.contains("permission")
        || code_l.contains("not_writable")
        || code_l == "forbidden";
    let named = match &code {
        Some(code) => format!("{context} ({status}, {code})"),
        None => format!("{context} ({status})"),
    };
    if refused {
        ProviderError::PermissionDenied(named)
    } else {
        ProviderError::ServerError(named)
    }
}

/// The kDrive root is not writable: it only holds the drive's top folders
/// (Private, Common documents). A refused write there says where to go instead.
fn explain_root_refusal(err: ProviderError, parent: &str) -> ProviderError {
    match err {
        ProviderError::PermissionDenied(_) if parent == "/" => ProviderError::PermissionDenied(
            "The kDrive root is not writable: it only holds the drive's top folders, such as Private and Common documents. Open one of them to add files or folders.".to_string(),
        ),
        other => other,
    }
}

#[derive(Debug, Deserialize)]
struct ApiError {
    code: Option<String>,
    description: Option<String>,
}

/// The /3/drive/{id}/files/{id}/files returns { result, data: [...] } at top level
/// but sometimes returns { result, data: { data: [...], has_more, cursor } }
/// We handle both shapes.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FilesPayload {
    Paginated {
        #[serde(default)]
        data: Vec<KDriveFile>,
        has_more: Option<bool>,
        cursor: Option<String>,
    },
    Flat(Vec<KDriveFile>),
}

#[derive(Debug, Deserialize)]
struct KDriveFile {
    id: i64,
    name: Option<String>,
    #[serde(rename = "type")]
    file_type: Option<String>, // "dir" or "file"
    size: Option<i64>,
    #[serde(rename = "last_modified_at")]
    last_modified: Option<i64>, // Unix timestamp
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DriveInfo {
    #[allow(dead_code)]
    id: Option<i64>,
    #[allow(dead_code)]
    name: Option<String>,
    used_size: Option<i64>,
    size: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct UploadResponse {
    #[allow(dead_code)]
    id: Option<i64>,
    #[allow(dead_code)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ShareLinkData {
    url: Option<String>,
    /// Unix seconds; 0 is none.
    valid_until: Option<i64>,
    /// kDrive keeps the link and opens it to nobody.
    access_blocked: Option<bool>,
    /// `public`, `password` or `inherit`.
    right: Option<String>,
    capabilities: Option<ShareLinkRights>,
    created_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ShareLinkRights {
    can_edit: Option<bool>,
}

impl ShareLinkData {
    fn stated(&self) -> super::StatedShareLink {
        super::StatedShareLink {
            edit: self.capabilities.as_ref().and_then(|can| can.can_edit),
            password: self.right.as_deref() == Some("password"),
            expires_at: self
                .valid_until
                .filter(|at| *at > 0)
                .and_then(|at| chrono::DateTime::from_timestamp(at, 0)),
        }
    }
}

#[derive(Debug, Deserialize)]
struct KDriveVersion {
    id: i64,
    file_id: Option<i64>,
    size: Option<i64>,
    created_at: Option<i64>,
    #[allow(dead_code)]
    user_id: Option<i64>,
    version_number: Option<i64>,
}

/// One page of the v3 versions listing. `cursor` and `has_more` sit beside
/// `data` at the top level of the envelope, as in the trash listing; the
/// files listing also answers them nested (`data: {data, has_more, cursor}`,
/// [`FilesPayload`]), and the versions endpoint is not documented, so both
/// shapes are read and neither cuts the listing at its first page.
#[derive(Debug, Deserialize)]
struct VersionsPage {
    data: Option<VersionsData>,
    has_more: Option<bool>,
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum VersionsData {
    Flat(Vec<KDriveVersion>),
    Nested {
        #[serde(default)]
        data: Vec<KDriveVersion>,
        has_more: Option<bool>,
        cursor: Option<String>,
    },
}

impl VersionsPage {
    /// The versions of the page (None for a page without `data`), whether
    /// more follow, and the cursor to them, from whichever shape the page
    /// has (the nested one first).
    fn into_parts(self) -> (Option<Vec<KDriveVersion>>, Option<bool>, Option<String>) {
        match self.data {
            Some(VersionsData::Flat(data)) => (Some(data), self.has_more, self.cursor),
            Some(VersionsData::Nested {
                data,
                has_more,
                cursor,
            }) => (
                Some(data),
                has_more.or(self.has_more),
                cursor.or(self.cursor),
            ),
            None => (None, self.has_more, self.cursor),
        }
    }
}

/// A versions answer in the order every `list_versions` answers in
/// ([`super::versions_current_first`]): the API answers oldest first by
/// default (`order=asc`), the dialog reads newest first.
/// kDrive lists only past versions (live 2026-11-16: three uploads, two
/// versions), oldest first; the versions dialog reads row 0 as the current
/// one, so the file comes first, then the versions newest first.
/// Each id is bound to the file id it was listed from
/// ([`super::bind_version_to_file`]): a version id is an integer the API
/// scopes by file in its URL, so a bare one sent after another file took the
/// path could reach that file's version of the same number. A row that names
/// another file (`file_id`) is not listed: its number would address the
/// version of the same number of this file.
/// `bind_current` binds the current row to what the listing saw of the
/// file ([`content_token`]), so its download reads the file only while it
/// still shows that size and that last change.
fn versions_in_dialog_order(
    mut versions: Vec<KDriveVersion>,
    file: &RemoteEntry,
    file_id: i64,
    bind_current: bool,
) -> Vec<FileVersion> {
    versions.retain(|v| v.file_id.is_none_or(|listed| listed == file_id));
    let file_id = file_id.to_string();
    // Newest first; two versions of one second by their sequence, the
    // version number (then the id, which kDrive hands out in order).
    versions
        .sort_by_key(|v| std::cmp::Reverse((v.created_at.unwrap_or(0), v.version_number, v.id)));
    let past = versions.iter().map(|v| {
        let modified = v.created_at.map(|ts| {
            chrono::DateTime::from_timestamp(ts, 0)
                .unwrap_or_default()
                .format("%Y-%m-%d %H:%M:%SZ")
                .to_string()
        });
        FileVersion {
            id: super::bind_version_to_file(&file_id, &v.id.to_string()),
            modified,
            size: v.size.unwrap_or(0).max(0) as u64,
            modified_by: v.version_number.map(|n| format!("v{}", n)),
            deleted: false,
        }
    });
    let current = FileVersion {
        id: if bind_current {
            super::bound_current_row(&file_id, &content_token(file))
        } else {
            super::bind_version_to_file(&file_id, super::CURRENT_VERSION_ID)
        },
        ..super::current_version_of(file)
    };
    std::iter::once(current).chain(past).collect()
}

/// What a listing sees of a file's contents: kDrive lists no content hash,
/// so its size and its last change (to the second).
fn content_token(file: &RemoteEntry) -> String {
    format!("{}/{}", file.size, file.modified.as_deref().unwrap_or(""))
}

// KD-010: Trash types: ready for use when StorageProvider trait adds trash methods.
// See docs/dev/guides/kDrive/14-trash.md for API details.
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct TrashFile {
    id: i64,
    name: Option<String>,
    #[serde(rename = "type")]
    file_type: Option<String>,
    size: Option<i64>,
    #[serde(rename = "last_modified_at")]
    last_modified: Option<i64>,
    deleted_at: Option<i64>,
    path: Option<String>,
    /// The folder the item was trashed from.
    #[serde(default)]
    parent_id: Option<i64>,
}

/// One page of the v3 trash listing: `cursor` and `has_more` sit beside
/// `data` at the top level of the envelope, not inside it.
#[derive(Debug, Deserialize)]
struct TrashListing {
    #[allow(dead_code)]
    result: Option<String>,
    #[serde(default)]
    data: Vec<TrashFile>,
    has_more: Option<bool>,
    cursor: Option<String>,
    error: Option<ApiError>,
}

// ─── Dir Cache ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DirInfo {
    id: i64,
    /// The path kDrive gave for the folder when it was cached, if it gave
    /// one: the folder is still where it was while kDrive gives it again.
    at: Option<String>,
}

// ─── Provider ────────────────────────────────────────────────────────────

/// M3: Maximum number of cached directory entries to prevent unbounded memory growth.
const DIR_CACHE_MAX_ENTRIES: usize = 10_000;

// ─── Chunked upload session ─────────────────────────────────────────────
//
// The contract is the one rclone v1.76.1 follows (`backend/kdrive/multipart.go`):
// `POST /3/…/upload/session/start`, each chunk on the `upload_url` the start
// returns, `POST /3/…/finish` and `DELETE /2/…/upload/session/{token}` on
// the API host.

/// Smallest chunk the kDrive API accepts, in bytes: decimal, not 1 MiB. The
/// last chunk of a file may be shorter.
const KDRIVE_CHUNK_MIN: u64 = 1_000_000;
/// Largest chunk the kDrive API accepts, in bytes: decimal, not 1 GiB.
const KDRIVE_CHUNK_MAX: u64 = 1_000_000_000;
/// Most chunks one upload session may hold.
const KDRIVE_CHUNK_PARTS_MAX: u64 = 10_000;
/// The chunk AeroFTP sends, and the largest file one POST carries. rclone
/// sends 20 MiB; 64 MiB is a quarter of the requests against kDrive's
/// 60-per-minute budget for the same four lanes.
const KDRIVE_CHUNK_SIZE: u64 = 64 * 1024 * 1024;
/// Chunks of one file in flight at once, as rclone sends them.
const KDRIVE_CHUNK_PARALLEL: u8 = 4;

/// What kDrive transfers can do, the same for a connected provider and for
/// the default the agent reads before any connection
/// (`default_transfer_optimization_hints_for_provider`).
pub(crate) fn kdrive_transfer_hints() -> TransferOptimizationHints {
    TransferOptimizationHints {
        supports_multipart: true,
        // The graph opens a session for a file of at least the threshold;
        // one POST carries a file of up to one chunk, as `upload()` does.
        multipart_threshold: KDRIVE_CHUNK_SIZE + 1,
        multipart_part_size: KDRIVE_CHUNK_SIZE,
        multipart_max_parallel: KDRIVE_CHUNK_PARALLEL,
        supports_resume_download: true,
        ..Default::default()
    }
}

/// The chunk size of a session for a file of `total` bytes: the advertised
/// size, widened until the file fits in 10 000 chunks, which is how the
/// transfer graph sizes its parts (`transfer_dag/builder.rs`). A size the API
/// would refuse is an error before any session opens.
fn kdrive_session_chunk(total: u64) -> Result<u64, ProviderError> {
    let part = KDRIVE_CHUNK_SIZE.max(total.div_ceil(KDRIVE_CHUNK_PARTS_MAX));
    if part > KDRIVE_CHUNK_MAX {
        return Err(ProviderError::TransferFailed(format!(
            "kDrive cannot take a file of {total} bytes in chunks: it would need chunks of {part} bytes, above the {KDRIVE_CHUNK_MAX} the API accepts"
        )));
    }
    Ok(part)
}

/// The number of chunks of a session for `total` bytes in chunks of `part`.
fn kdrive_chunk_count(total: u64, part: u64) -> u64 {
    total.div_ceil(part).max(1)
}

/// The length chunk `number` (1-based) has: `part` bytes, the rest of the
/// file for the last one. An error for a chunk size the API refuses or a
/// chunk the session does not have.
fn kdrive_chunk_len(total: u64, number: u32, part: u64) -> Result<u64, ProviderError> {
    if !(KDRIVE_CHUNK_MIN..=KDRIVE_CHUNK_MAX).contains(&part) {
        return Err(ProviderError::TransferFailed(format!(
            "kDrive chunks hold {KDRIVE_CHUNK_MIN} to {KDRIVE_CHUNK_MAX} bytes, not {part}"
        )));
    }
    let count = kdrive_chunk_count(total, part);
    if number == 0 || u64::from(number) > count {
        return Err(ProviderError::TransferFailed(format!(
            "kDrive chunk {number} is not one of the {count} chunks of its session"
        )));
    }
    let offset = (u64::from(number) - 1) * part;
    Ok(part.min(total - offset))
}

/// The lowercase hex kDrive writes for an XXH3-64 digest.
fn kdrive_hex(digest: u64) -> String {
    format!("{digest:016x}")
}

/// The hex digest in a kDrive hash (`xxh3:…`, or `N:xxh3:…` for a file sent
/// in chunks) and whether it is that nested kind. `None` for a value that is
/// not hex.
fn kdrive_parse_hash(value: &str) -> Option<(String, bool)> {
    let (hex, nested) = match value.strip_prefix("N:xxh3:") {
        Some(rest) => (rest, true),
        None => (value.strip_prefix("xxh3:").unwrap_or(value), false),
    };
    // XXH3-64 is 16 hex digits. A shorter even length still looks like hex,
    // and a finish would then treat it as a confirmed mismatch and trash
    // the file.
    let is_hex = hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    is_hex.then(|| (hex.to_ascii_lowercase(), nested))
}

/// The hash kDrive keeps for a file sent in chunks: XXH3-64 of the chunks'
/// lowercase hex digests, joined in chunk order (rclone's `NestedChunkHash`).
fn kdrive_nested_hash(chunk_hashes: &[String]) -> String {
    kdrive_hex(xxhash_rust::xxh3::xxh3_64(chunk_hashes.concat().as_bytes()))
}

/// The local file's modification time in Unix seconds, 0 when unreadable,
/// as the single POST has always sent it.
fn kdrive_modified_secs(local_path: &str) -> u64 {
    std::fs::metadata(local_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What an upload session needs between its calls, kept as JSON in
/// `MultipartHandle::upload_id`, whose `Debug` hides it: the token opens the
/// session. No `Debug` here for the same reason.
#[derive(Serialize, Deserialize, Clone)]
struct KDriveChunkSession {
    token: String,
    upload_url: String,
    part: u64,
    total: u64,
}

impl KDriveChunkSession {
    fn encode(&self) -> String {
        serde_json::to_string(self).expect("KDriveChunkSession is always serializable")
    }

    fn decode(upload_id: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(upload_id)
            .map_err(|_| ProviderError::Other("Not a kDrive upload session handle".to_string()))
    }
}

#[derive(Deserialize)]
struct SessionStarted {
    token: String,
    upload_url: String,
}

#[derive(Deserialize)]
struct ChunkReceived {
    #[serde(default)]
    hash: Option<String>,
}

#[derive(Deserialize)]
struct SessionFinished {
    file: FinishedFile,
}

#[derive(Deserialize)]
struct FinishedFile {
    id: i64,
    #[serde(default)]
    hash: Option<String>,
}

#[derive(Deserialize)]
struct FileHash {
    hash: Option<String>,
}

/// The HTTP client kDrive talks through. Chunk posts pass `follow_redirects`
/// false: the body is replayable, so a redirect would send it to a host the
/// session URL check never saw.
fn kdrive_http_client(follow_redirects: bool) -> reqwest::Client {
    let build = |follow: bool| {
        let mut builder = reqwest::Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .connect_timeout(crate::providers::http_limits::limit(
                std::time::Duration::from_secs(30),
            ))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ));
        if !follow {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        builder.build()
    };
    build(follow_redirects).unwrap_or_else(|_| {
        build(follow_redirects).unwrap_or_else(|_| {
            // `Client::new()` follows redirects. A chunk post must not, even
            // when the configured builder cannot be constructed.
            let mut fallback = reqwest::Client::builder();
            if !follow_redirects {
                fallback = fallback.redirect(reqwest::redirect::Policy::none());
            }
            fallback.build().unwrap_or_else(|_| {
                if follow_redirects {
                    reqwest::Client::new()
                } else {
                    reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .expect("kDrive chunk client refuses redirects")
                }
            })
        })
    })
}

/// Cloned for a transfer worker: the token is static, so a clone signs its
/// requests as the provider does.
#[derive(Clone)]
pub struct KDriveProvider {
    config: KDriveConfig,
    client: reqwest::Client,
    /// Chunk posts do not follow redirects. A replayable body would otherwise
    /// be sent to whatever host a 3xx named, token and bytes included.
    chunk_client: reqwest::Client,
    /// Cancel tasks a dropped pre-finish guard started. `disconnect` waits
    /// for them, so Ctrl-C does not exit before the DELETE is sent.
    pending_cancel: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// True while a direct `upload_in_chunks` has sent finish and has not yet
    /// received a definite outcome, so Ctrl-C callers show reconciliation
    /// guidance instead of claiming the upload did not finish.
    finish_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Optional batch executor flag flipped right before the finish HTTP
    /// request is sent (after `tpslimit::maybe_acquire()`).
    batch_finish_dispatched:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>>,
    connected: bool,
    root_file_id: i64,
    current_path: String,
    current_file_id: i64,
    dir_cache: HashMap<String, DirInfo>,
    /// Test-only API base (`http://127.0.0.1:port`) for local HTTP fixtures.
    /// Production paths never set it.
    #[cfg(test)]
    api_base_override: Option<String>,
    /// Test-only stand-in for the request-limiter wait before the finish is
    /// built: `.0` is notified when the finish reaches it, `.1` releases it.
    #[cfg(test)]
    pre_finish_gate: Option<std::sync::Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
}

impl KDriveProvider {
    /// A transfer session of its own. The finish state is per upload, so it is
    /// not shared with the instance it came from: with one shared flag, a
    /// concurrent upload on a sibling session reset it to `false` at its start
    /// while this session's finish was in flight, and a drop then sent DELETE
    /// for a session kDrive may already have closed onto the file. The cancel
    /// tasks stay shared, so `disconnect` on any of them still waits for all.
    fn transfer_clone(&self) -> Self {
        let mut clone = self.clone();
        clone.finish_in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        clone.batch_finish_dispatched = std::sync::Arc::new(std::sync::Mutex::new(None));
        clone
    }

    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: KDriveConfig) -> Self {
        let client = kdrive_http_client(true);
        let chunk_client = kdrive_http_client(false);
        Self {
            config,
            client,
            chunk_client,
            pending_cancel: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            finish_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            batch_finish_dispatched: std::sync::Arc::new(std::sync::Mutex::new(None)),
            connected: false,
            root_file_id: 1,
            current_path: "/".to_string(),
            current_file_id: 1,
            dir_cache: HashMap::new(),
            #[cfg(test)]
            api_base_override: None,
            #[cfg(test)]
            pre_finish_gate: None,
        }
    }

    /// Base of the Infomaniak API.
    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.api_base_override {
            return base.as_str();
        }
        API_BASE
    }

    // ─── Helpers ─────────────────────────────────────────────────────────

    /// Pure auth-gate decision for the kDrive `connect` handshake. A 401 means the API
    /// token is invalid; a 404 means the configured drive_id does not exist. Both surface
    /// as `AuthenticationFailed` with an actionable Infomaniak hint. Any other status
    /// returns `None`, leaving the caller to read the body and map it (success or a
    /// body-bearing `ConnectionFailed`). Extracted from `connect` so the decision is
    /// unit-testable without a live `reqwest::Response`; behaviour is identical.
    fn classify_kdrive_connect_auth(status: u16, drive_id: &str) -> Option<ProviderError> {
        match status {
            401 => Some(ProviderError::AuthenticationFailed(
                "Invalid API token. Generate one at manager.infomaniak.com > Developer > API Tokens".to_string(),
            )),
            404 => Some(ProviderError::AuthenticationFailed(format!(
                "Drive ID '{}' not found. Check your kDrive ID in the Infomaniak dashboard.",
                drive_id
            ))),
            _ => None,
        }
    }

    /// M3: Insert into dir_cache with eviction when cap is reached.
    /// Clears the entire cache when it exceeds DIR_CACHE_MAX_ENTRIES,
    /// allowing it to repopulate naturally during navigation.
    fn dir_cache_insert(&mut self, key: String, value: DirInfo) {
        if self.dir_cache.len() >= DIR_CACHE_MAX_ENTRIES {
            kdrive_log(&format!(
                "dir_cache reached {} entries, evicting all",
                self.dir_cache.len()
            ));
            self.dir_cache.clear();
        }
        self.dir_cache.insert(key, value);
    }

    /// Cache the folder `id` under `path` only when kDrive placed it at that
    /// very path (`at`): a folder seen elsewhere, its parent moved between
    /// two reads, would hold the id of a folder that is not at the path, and
    /// a later confirmation of the place it was seen would pass.
    fn cache_folder_seen(&mut self, path: String, id: i64, at: Option<String>) {
        if at.as_deref() == Some(path.as_str()) {
            self.dir_cache_insert(path, DirInfo { id, at });
        } else {
            self.dir_cache.remove(&path);
        }
    }

    /// M7: Returns Result instead of silently falling back to an empty header on invalid tokens.
    /// An empty Authorization header would cause silent auth failures that are hard to debug.
    fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        HeaderValue::from_str(&format!("Bearer {}", self.config.api_token.expose_secret())).map_err(
            |e| {
                ProviderError::AuthenticationFailed(format!(
                    "Invalid characters in API token: {}",
                    e
                ))
            },
        )
    }

    /// Enumerate the kDrive accounts accessible to this bearer token. The
    /// provider data plane needs a drive id in every URL, so discovery must use
    /// the account-level `/2/drive` endpoint before constructing those URLs.
    /// Infomaniak requires `account_id`, sourced from the authenticated profile
    /// rather than guessed or requested from the user.
    ///
    /// INVARIANT: this method must never interpolate `config.drive_id`. Its
    /// caller cannot have a real one yet, so it passes a numeric placeholder
    /// purely to satisfy the anti-traversal check in `KDriveConfig`
    /// (`discovery_bucket_placeholder` in provider_commands.rs). Reading
    /// `drive_id` here would silently address drive 0.
    pub async fn discover_drives(&self) -> Result<Vec<(String, String)>, ProviderError> {
        let profile_response = self
            .get_with_retry(&format!("{}/2/profile", self.api_base()))
            .await?;
        let profile_status = profile_response.status();
        let profile_body = profile_response.bytes().await.map_http_err(|e| {
            ProviderError::NetworkError(format!("Profile discovery read failed: {e}"))
        })?;
        if !profile_status.is_success() {
            return Err(Self::discovery_http_error(
                profile_status,
                &profile_body,
                "Could not read the Infomaniak account profile",
            ));
        }
        let profile: serde_json::Value = serde_json::from_slice(&profile_body).map_err(|e| {
            ProviderError::ServerError(format!(
                "Profile discovery response parse failed: {}",
                super::json_parse_error(&e)
            ))
        })?;
        let account_id = Self::profile_account_id(&profile).ok_or_else(|| {
            ProviderError::ServerError(
                "Infomaniak profile did not return a current account id".to_string(),
            )
        })?;

        let response = self
            .get_with_retry(&format!(
                "{}/2/drive?account_id={account_id}",
                self.api_base()
            ))
            .await?;
        let status = response.status();
        let body = response.bytes().await.map_http_err(|e| {
            ProviderError::NetworkError(format!("Drive discovery read failed: {e}"))
        })?;
        if !status.is_success() {
            return Err(Self::discovery_http_error(
                status,
                &body,
                "Could not list accessible kDrive accounts",
            ));
        }
        let parsed: ApiResponse<Vec<DriveInfo>> = serde_json::from_slice(&body).map_err(|e| {
            ProviderError::ServerError(format!(
                "Accessible drives response parse failed: {}",
                super::json_parse_error(&e)
            ))
        })?;
        let mut drives: Vec<(String, String)> = parsed
            .data
            .unwrap_or_default()
            .into_iter()
            .filter_map(|drive| {
                let id = drive.id?;
                let id = id.to_string();
                let label = drive
                    .name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| id.clone());
                Some((id, label))
            })
            .collect();
        // Same rule as `provider_discover_targets`: `dedup_by` removes only
        // ADJACENT equals, so it runs against the id it compares, and the label
        // sort is applied afterwards for presentation.
        drives.sort_by(|a, b| a.0.cmp(&b.0));
        drives.dedup_by(|left, right| left.0 == right.0);
        drives.sort_by_key(|drive| drive.1.to_lowercase());
        Ok(drives)
    }

    fn profile_account_id(profile: &serde_json::Value) -> Option<i64> {
        profile
            .pointer("/data/preferences/account/current_account_id")
            .and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
            })
    }

    /// Recognise Infomaniak's "your token lacks a scope" refusal and say what
    /// to do about it, because the answer is in the payload and unreadable there.
    ///
    /// Discovery needs an `account_id`, and there is no way to obtain one with a
    /// `drive`-only token: `/2/profile` requires `user_info`, `/2/accounts`
    /// requires `accounts`, and `/2/drive` without the parameter is a 422. That
    /// was measured against the live API rather than read off the documentation,
    /// so the remedy really is a differently scoped token and not a different
    /// endpoint. See #650. Measured against the live API with a `drive`-only
    /// token: `/2/profile` 403 `user_info`, `/2/accounts` and `/1/account` 403
    /// `accounts`, `/2/drive` without the parameter 422 "The account id field is
    /// required", `/2/drives` and `/3/drive` 404. `/2/drive/init` is the one
    /// endpoint that answers 200 on a `drive`-only token, and it returns an
    /// `ips.uuid`, not an account id, so it is not a way around this.
    ///
    /// The scope names come from `error.context.scopes` rather than from the
    /// prose in `description`: a description is a sentence somebody may reword,
    /// and a message that parses prose starts lying the day it changes.
    fn missing_scope_hint(body: &[u8]) -> Option<String> {
        let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
        if parsed.get("error")?.get("code")?.as_str()? != "all_scopes" {
            return None;
        }
        // `context.scopes` is one condition more than `code`, so losing it would
        // send exactly those replies back to the raw JSON: a defect that returns
        // for a subset is harder to see than one that returns for all. The
        // fallback names no scope and still says what to do.
        let scopes: Vec<&str> = parsed
            .get("error")
            .and_then(|e| e.get("context"))
            .and_then(|c| c.get("scopes"))
            .and_then(|s| s.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if scopes.is_empty() {
            return Some(
                "this API token is missing a scope that Infomaniak did not name. \
                 Fetching the Drive ID needs `user_info` alongside `drive`, so \
                 generate a new token with both at \
                 https://manager.infomaniak.com/v3/ng/profile/user/token/list"
                    .to_string(),
            );
        }
        // These names come out of the response body, so they get the same
        // treatment the body was already getting: `sanitize_api_error` keeps one
        // line, caps the length and strips anything that looks like a secret.
        // The guard was never there because scope names are dangerous, it was
        // there because a response body is not something to make assumptions
        // about, and a branch added beside it does not inherit it for free.
        // The count is capped for the same reason: an array of a hundred long
        // entries would otherwise produce a message with no bound at all.
        const MAX_LISTED: usize = 4;
        let listed: Vec<String> = scopes
            .iter()
            .take(MAX_LISTED)
            .map(|s| format!("`{}`", sanitize_api_error(s)))
            .collect();
        let and_more = if scopes.len() > MAX_LISTED {
            format!(" and {} more", scopes.len() - MAX_LISTED)
        } else {
            String::new()
        };
        Some(format!(
            "this API token is missing the {}{} scope, so add it to the token's \
             existing scopes and generate a new one at \
             https://manager.infomaniak.com/v3/ng/profile/user/token/list",
            listed.join(" and "),
            and_more
        ))
    }

    fn discovery_http_error(
        status: reqwest::StatusCode,
        body: &[u8],
        context: &str,
    ) -> ProviderError {
        let text = String::from_utf8_lossy(body);
        let message = match Self::missing_scope_hint(body) {
            Some(hint) => format!("{context} ({status}): {hint}"),
            None => format!("{context} ({status}): {}", sanitize_api_error(&text)),
        };
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            ProviderError::AuthenticationFailed(message)
        } else {
            ProviderError::ServerError(message)
        }
    }

    /// KD-004: Send a GET request with automatic retry on 429/5xx
    async fn get_with_retry(&self, url: &str) -> Result<reqwest::Response, ProviderError> {
        let request = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                // Without the URL: an upload session's token is in its path.
                ProviderError::ConnectionFailed(format!("Request failed: {}", e.without_url()))
            })
    }

    /// KD-004: Send a POST request with automatic retry on 429/5xx
    async fn post_with_retry(
        &self,
        url: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<reqwest::Response, ProviderError> {
        let request = self
            .client
            .post(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, content_type)
            .body(body)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                // Without the URL: an upload session's token is in its path.
                ProviderError::ConnectionFailed(format!("Request failed: {}", e.without_url()))
            })
    }

    /// The share link of the file `file_id`, if it has one.
    async fn current_share_link(
        &self,
        file_id: i64,
    ) -> Result<Option<ShareLinkData>, ProviderError> {
        let url = self.api_url_v2(&format!("/files/{}/link", file_id));
        let resp = self.get_with_retry(&url).await?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        let body = resp.text().await.map_http_err(|e| {
            ProviderError::ServerError(format!(
                "Read share link response failed: {}",
                e.without_url()
            ))
        })?;
        if !status.is_success() || says_error(&body) {
            return Err(api_failure("Read share link failed", Some(status), &body));
        }
        let answer: ApiResponse<ShareLinkData> = serde_json::from_str(&body).map_err(|e| {
            ProviderError::ServerError(format!(
                "Parse share link response failed: {}",
                super::json_parse_error(&e)
            ))
        })?;
        Ok(answer.data)
    }

    /// Remove the share link of the file `file_id`.
    async fn delete_share_link(&self, file_id: i64) -> Result<(), ProviderError> {
        let url = self.api_url_v2(&format!("/files/{}/link", file_id));
        let resp = self.delete_with_retry(&url).await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        // A 2xx can still say `result: error`, with the link where it was.
        let removed = serde_json::from_str::<ApiResponse<serde_json::Value>>(&body)
            .is_ok_and(|a| a.result.as_deref() == Some("success") && a.error.is_none());
        if !status.is_success() || !removed {
            return Err(api_failure("Remove share link failed", Some(status), &body));
        }
        Ok(())
    }

    /// KD-004: Send a DELETE request with automatic retry on 429/5xx
    async fn delete_with_retry(&self, url: &str) -> Result<reqwest::Response, ProviderError> {
        let request = self
            .client
            .delete(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                // Without the URL: an upload session's token is in its path.
                ProviderError::ConnectionFailed(format!("Request failed: {}", e.without_url()))
            })
    }

    fn api_url_v2(&self, path: &str) -> String {
        format!(
            "{}/2/drive/{}{}",
            self.api_base(),
            self.config.drive_id,
            path
        )
    }

    fn api_url_v3(&self, path: &str) -> String {
        format!(
            "{}/3/drive/{}{}",
            self.api_base(),
            self.config.drive_id,
            path
        )
    }

    fn normalize_path(path: &str) -> String {
        // Spaces are part of a name: ` a` and `a ` are not `a`.
        let path = path.replace('\\', "/");
        if path.is_empty() || path == "/" {
            return "/".to_string();
        }
        let p = if path.starts_with('/') {
            path
        } else {
            format!("/{}", path)
        };
        p.trim_end_matches('/').to_string()
    }

    fn resolve_path(&self, path: &str) -> String {
        // "." or empty means current directory
        if path.is_empty() || path == "." {
            return self.current_path.clone();
        }
        // Check leading slash on the raw input before normalizing -
        // normalize_path unconditionally prepends "/", which would otherwise
        // make every relative input appear absolute and skip the current_path join.
        // `normalize_path` takes `\` for a separator: a leading one is the root too.
        if path.starts_with(['/', '\\']) {
            return Self::normalize_path(path);
        }
        let base = self.current_path.trim_end_matches('/');
        Self::normalize_path(&format!("{}/{}", base, path))
    }

    fn split_path(path: &str) -> (&str, &str) {
        let normalized = path.trim_end_matches('/');
        match normalized.rfind('/') {
            Some(0) | None => ("/", normalized.trim_start_matches('/')),
            Some(pos) => (&normalized[..pos], &normalized[pos + 1..]),
        }
    }

    // ─── Folder Resolution ───────────────────────────────────────────────

    /// The id of the folder at `path`, for a read: each name matched
    /// exactly first, and in another letter case as the fallback.
    async fn resolve_folder_id(&mut self, path: &str) -> Result<i64, ProviderError> {
        self.resolve_folder(path, true).await
    }

    /// The id of the folder at `path` with every name matched exactly, for a
    /// step that changes or destroys what it finds under it: `rm /docs/x`
    /// beside only `Docs` deleted `Docs/x`. The cache is trusted, because
    /// only exact matches are ever written to it.
    async fn resolve_folder_id_exact(&mut self, path: &str) -> Result<i64, ProviderError> {
        self.resolve_folder(path, false).await
    }

    /// Whether the folder at `resolved` is cached, that is, was resolved
    /// with every name matched exactly: a folder under it may be cached
    /// under its path. A listing or a mkdir under a path resolved through
    /// the fallback caches nothing, or the path of another folder would
    /// hold its children's ids.
    fn is_cached_exactly(&self, resolved: &str) -> bool {
        resolved == "/" || self.dir_cache.contains_key(resolved)
    }

    /// The walk behind [`Self::resolve_folder_id`] and
    /// [`Self::resolve_folder_id_exact`]. Only exact matches are cached, and
    /// nothing below a name matched in another case: a spelling the fallback
    /// resolved (`cd /docs` beside only `Docs`) kept the id of `Docs` after
    /// another client made a real `docs`, and a later `rm` under `/docs`
    /// acted inside `Docs`.
    ///
    /// A walk that took a folder from the cache is confirmed by one request:
    /// kDrive must still give the deepest cached folder the path it gave
    /// when it was cached. Another client may have moved that folder away
    /// and made a new one under its name, and every operation under the
    /// path would then act inside the moved one; on a mismatch the ids on
    /// the way are forgotten and the path walked again, each name looked up
    /// in the folder the server just returned.
    async fn resolve_folder(&mut self, path: &str, other_case: bool) -> Result<i64, ProviderError> {
        let normalized = Self::normalize_path(path);
        if normalized == "/" {
            return Ok(self.root_file_id);
        }
        let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        // The deepest folder on the way with a cached id is confirmed before
        // anything is looked up or cached below it, so a child of a folder
        // moved away is never taken (or cached with the moved folder's path)
        // for one at the path. A folder not where it was forgets the ids on
        // the way, and the path is walked from the root.
        let deepest = (1..=parts.len()).rev().find_map(|depth| {
            let prefix = format!("/{}", parts[..depth].join("/"));
            self.dir_cache
                .get(&prefix)
                .map(|info| (info.id, info.at.is_some().then_some(prefix), depth))
        });
        let (start_id, start) = match deepest {
            Some((id, at, depth)) if self.folder_is_at(id, at.as_deref()).await? => (id, depth),
            Some(_) => {
                super::forget_cached_ancestors(&mut self.dir_cache, &normalized);
                (self.root_file_id, 0)
            }
            None => (self.root_file_id, 0),
        };
        self.walk_folder(&parts, start, start_id, other_case).await
    }

    /// Whether kDrive gives the folder `folder_id` the path `at` now, the
    /// path it was asked for (kDrive's paths start at the drive root, id 1,
    /// which is this provider's root). A folder cached with no path cannot
    /// be confirmed, and a folder gone (404) is not there.
    async fn folder_is_at(&self, folder_id: i64, at: Option<&str>) -> Result<bool, ProviderError> {
        let Some(at) = at else {
            return Ok(false);
        };
        let url = self.api_url_v3(&format!("/files/{folder_id}?with=path"));
        let resp = self.get_with_retry(&url).await?;
        if resp.status().as_u16() == 404 {
            return Ok(false);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Look up folder failed", Some(status), &body));
        }
        let found: ApiResponse<KDriveFile> = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Parse folder response failed: {}", e))
        })?;
        Ok(found.data.is_some_and(|folder| {
            folder.file_type.as_deref() == Some("dir") && folder.path.as_deref() == Some(at)
        }))
    }

    /// The walk behind [`Self::resolve_folder`]: from `start_id`, the
    /// folder of the first `start` parts, each later part is looked up live
    /// in the folder kDrive just returned.
    async fn walk_folder(
        &mut self,
        parts: &[&str],
        start: usize,
        start_id: i64,
        other_case: bool,
    ) -> Result<i64, ProviderError> {
        let mut current_id = start_id;
        let mut current_path = String::new();
        for part in &parts[..start] {
            current_path = format!("{}/{}", current_path, part);
        }
        let mut exact_so_far = true;

        for part in &parts[start..] {
            current_path = format!("{}/{}", current_path, part);

            // KD-011: List children with pagination to handle directories with >200 entries
            let base_url = self.api_url_v3(&format!("/files/{}/files", current_id));
            let mut cursor: Option<String> = None;
            let mut found = false;
            let mut case_insensitive_match: Option<i64> = None;

            'pagination: loop {
                let url = match cursor {
                    Some(ref c) => format!("{}?with=path&cursor={}", base_url, c),
                    None => format!("{}?with=path", base_url),
                };

                let resp = self.get_with_retry(&url).await?;

                if !resp.status().is_success() {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(api_failure(
                        &format!("List {} failed", current_path),
                        Some(status),
                        &body,
                    ));
                }

                let api_resp: ApiResponse<FilesPayload> = resp.json().await.map_http_err(|e| {
                    ProviderError::ServerError(format!("Parse list response failed: {}", e))
                })?;

                let (files, has_more, next_cursor) = match api_resp.data {
                    Some(FilesPayload::Paginated {
                        data,
                        has_more,
                        cursor: c,
                    }) => (data, has_more, c),
                    Some(FilesPayload::Flat(data)) => (data, Some(false), None),
                    None => (vec![], Some(false), None),
                };

                // KD-003: Try exact match first, then case-insensitive fallback
                for file in &files {
                    if file.file_type.as_deref() == Some("dir") {
                        if let Some(ref name) = file.name {
                            if name == *part {
                                // A child kDrive places elsewhere than the
                                // path walked: its folder moved after it was
                                // confirmed, and the child is not the one
                                // at the path. Not `NotFound`: the path may
                                // well hold its item, and a sync that read
                                // absence would upload over it.
                                if exact_so_far
                                    && file.path.as_deref().is_some_and(|at| at != current_path)
                                {
                                    return Err(ProviderError::ServerError(format!(
                                        "'{current_path}' moved while it was looked up: \
                                         nothing was changed, try again"
                                    )));
                                }
                                // Exact match: use immediately
                                if exact_so_far {
                                    self.cache_folder_seen(
                                        current_path.clone(),
                                        file.id,
                                        file.path.clone(),
                                    );
                                }
                                current_id = file.id;
                                found = true;
                                break 'pagination;
                            } else if other_case
                                && case_insensitive_match.is_none()
                                && name.eq_ignore_ascii_case(part)
                            {
                                case_insensitive_match = Some(file.id);
                            }
                        }
                    }
                }

                if has_more != Some(true) || next_cursor.is_none() {
                    // No more pages: use case-insensitive match if found,
                    // and cache neither it nor anything below it.
                    if let Some(id) = case_insensitive_match {
                        exact_so_far = false;
                        current_id = id;
                        found = true;
                    }
                    break;
                }
                cursor = next_cursor;
            }

            if !found {
                return Err(ProviderError::NotFound(format!(
                    "Folder '{}' not found in {}",
                    part, current_path
                )));
            }
        }

        Ok(current_id)
    }

    /// Find a file by name in a given folder, returns (file_id, is_dir)
    /// KD-003: Exact match first, case-insensitive fallback
    /// KD-004: Uses retry wrapper for transient errors
    async fn find_file_in_folder(
        &self,
        folder_id: i64,
        filename: &str,
    ) -> Result<Option<(i64, bool)>, ProviderError> {
        self.find_in_folder(folder_id, filename, true).await
    }

    /// [`Self::find_file_in_folder`] without the fallback to another letter
    /// case, for a step that destroys, overwrites or publishes what it finds.
    /// kDrive is taken to keep `A.txt` and `a.txt` as two items (as rclone
    /// lists it), so the fallback can answer an item other than the one
    /// named: `rm /a.txt` beside only `A.txt` trashed `A.txt`, a share link
    /// asked for `a.txt` published `A.txt` or removed its link, and a version
    /// restore rolled `A.txt` back.
    async fn find_exact_in_folder(
        &self,
        folder_id: i64,
        filename: &str,
    ) -> Result<Option<(i64, bool)>, ProviderError> {
        self.find_in_folder(folder_id, filename, false).await
    }

    /// The item named `filename` in `folder_id`: the exact name first, and
    /// when `other_case`, another letter case as the fallback.
    async fn find_in_folder(
        &self,
        folder_id: i64,
        filename: &str,
        other_case: bool,
    ) -> Result<Option<(i64, bool)>, ProviderError> {
        let base_url = self.api_url_v3(&format!("/files/{}/files", folder_id));
        let mut cursor: Option<String> = None;
        let mut case_insensitive_match: Option<(i64, bool)> = None;

        loop {
            let url = match cursor {
                Some(ref c) => format!("{}?cursor={}", base_url, c),
                None => base_url.clone(),
            };

            let resp = self.get_with_retry(&url).await?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                // A 404 on the folder-items listing is an absence, not a server
                // fault: map it to NotFound so `exists()` returns Ok(false) instead
                // of propagating an Err (the class of bug that broke the pCloud
                // crypt-overlay probe). Any other status stays a ServerError.
                if status.as_u16() == 404 {
                    return Err(ProviderError::NotFound(sanitize_api_error(&body)));
                }
                return Err(api_failure("Find file failed", Some(status), &body));
            }

            let api_resp: ApiResponse<FilesPayload> = resp.json().await.map_http_err(|e| {
                ProviderError::ServerError(format!("Parse find response failed: {}", e))
            })?;

            let (files, has_more, next_cursor) = match api_resp.data {
                Some(FilesPayload::Paginated {
                    data,
                    has_more,
                    cursor: c,
                }) => (data, has_more, c),
                Some(FilesPayload::Flat(data)) => (data, Some(false), None),
                None => (vec![], Some(false), None),
            };

            for file in &files {
                if let Some(ref name) = file.name {
                    let is_dir = file.file_type.as_deref() == Some("dir");
                    if name == filename {
                        // Exact match: return immediately
                        return Ok(Some((file.id, is_dir)));
                    } else if other_case
                        && case_insensitive_match.is_none()
                        && name.eq_ignore_ascii_case(filename)
                    {
                        case_insensitive_match = Some((file.id, is_dir));
                    }
                }
            }

            if has_more != Some(true) || next_cursor.is_none() {
                break;
            }
            cursor = next_cursor;
        }

        // Fall back to case-insensitive match if no exact match found
        Ok(case_insensitive_match)
    }
}

// ─── StorageProvider Implementation ──────────────────────────────────────

#[async_trait]
impl StorageProvider for KDriveProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::KDrive
    }

    fn display_name(&self) -> String {
        format!("kDrive ({})", self.config.drive_id)
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        kdrive_log(&format!(
            "Connecting to kDrive (drive_id={})",
            self.config.drive_id
        ));

        // Validate token + drive_id by fetching drive info
        let url = self.api_url_v2("");
        kdrive_log(&format!("Connect URL: {}", url));
        let resp = self.get_with_retry(&url).await.map_err(|e| {
            kdrive_log(&format!("Connection error: {}", e));
            // Returned unchanged on purpose. get_with_retry propagates
            // AuthenticationFailed from auth_header, and rewrapping it as
            // ConnectionFailed would not just repeat the prefix, it would
            // change the class of the error the caller sees.
            e
        })?;

        let status = resp.status();
        if let Some(e) = Self::classify_kdrive_connect_auth(status.as_u16(), &self.config.drive_id)
        {
            return Err(e);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ConnectionFailed(format!(
                "kDrive connection failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }

        // Parse drive info to confirm access
        let _drive_info: ApiResponse<DriveInfo> = resp.json().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("Failed to parse drive info: {}", e))
        })?;

        // Initialize root
        self.root_file_id = 1;
        self.current_file_id = self.root_file_id;
        self.current_path = "/".to_string();
        self.dir_cache_insert(
            "/".to_string(),
            DirInfo {
                id: self.root_file_id,
                at: None,
            },
        );

        // Navigate to initial path if specified
        if let Some(ref initial) = self.config.initial_path {
            // As given: a name may begin or end with a space.
            let initial = initial.to_string();
            if !initial.is_empty() && initial != "/" {
                let normalized = Self::normalize_path(&initial);
                kdrive_log(&format!("Navigating to initial path: {}", normalized));
                match self.resolve_folder_id(&normalized).await {
                    Ok(id) => {
                        self.current_path = normalized;
                        self.current_file_id = id;
                    }
                    Err(e) => {
                        let _ = self.disconnect().await;
                        return Err(super::start_folder_error(&normalized, e));
                    }
                }
            }
        }

        self.connected = true;
        kdrive_log("Connected successfully");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.current_path = "/".to_string();
        self.current_file_id = 1;
        self.dir_cache.clear();
        // The same grace the CLI allows an interrupted disconnect. A
        // pre-finish cancel started by dropping the upload is waited here,
        // so the process does not exit before that DELETE is sent. A cancel
        // after finish may have been sent is never registered.
        let pending = std::mem::take(
            &mut *self
                .pending_cancel
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        for task in pending {
            let _ = tokio::time::timeout_at(deadline, task).await;
        }
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn finish_was_in_flight(&self) -> bool {
        self.finish_in_flight
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn forget_finish(&mut self) {
        self.finish_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn abort_after_finish_is_unsafe(&self) -> bool {
        true
    }

    fn set_finish_dispatch_signal(
        &mut self,
        signal: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) {
        *self
            .batch_finish_dispatched
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = signal;
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let new_path = if path.starts_with('/') {
            Self::normalize_path(path)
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
            let base = self.current_path.trim_end_matches('/');
            format!("{}/{}", base, path)
        };

        let folder_id = self.resolve_folder_id(&new_path).await?;
        self.current_file_id = folder_id;
        self.current_path = new_path;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.cd("..").await
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let resolved = self.resolve_path(path);
        let folder_id = self.resolve_folder_id(&resolved).await?;
        let cache_children = self.is_cached_exactly(&resolved);

        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;

        let base_url = self.api_url_v3(&format!("/files/{}/files", folder_id));

        loop {
            let url = match cursor {
                Some(ref c) => format!("{}?cursor={}", base_url, c),
                None => base_url.clone(),
            };

            let resp = self.get_with_retry(&url).await?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(api_failure(
                    &format!("List {} failed", resolved),
                    Some(status),
                    &body,
                ));
            }

            let api_resp: ApiResponse<FilesPayload> = resp.json().await.map_http_err(|e| {
                ProviderError::ServerError(format!("Parse list response failed: {}", e))
            })?;

            let (files, has_more, next_cursor) = match api_resp.data {
                Some(FilesPayload::Paginated {
                    data,
                    has_more,
                    cursor: c,
                }) => (data, has_more, c),
                Some(FilesPayload::Flat(data)) => (data, Some(false), None),
                None => (vec![], Some(false), None),
            };

            for file in files {
                let name = file.name.unwrap_or_else(|| format!("unnamed_{}", file.id));
                let is_dir = file.file_type.as_deref() == Some("dir");
                let size = file.size.unwrap_or(0).max(0) as u64;
                let modified = file.last_modified.map(|ts| {
                    chrono::DateTime::from_timestamp(ts, 0)
                        .unwrap_or_default()
                        .format("%Y-%m-%d %H:%M:%SZ")
                        .to_string()
                });

                // Cache directories
                if is_dir {
                    let dir_path = if resolved == "/" {
                        format!("/{}", name)
                    } else {
                        format!("{}/{}", resolved, name)
                    };
                    if cache_children {
                        self.cache_folder_seen(dir_path, file.id, file.path.clone());
                    }
                }

                let entry_path = if resolved == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", resolved, name)
                };

                entries.push(RemoteEntry {
                    name,
                    path: entry_path,
                    is_dir,
                    size,
                    modified,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    metadata: HashMap::new(),
                    mime_type: None,
                });
            }

            if has_more != Some(true) || next_cursor.is_none() {
                break;
            }
            cursor = next_cursor;
        }

        // A listing does not move the current folder: `cd` does. Moved, a
        // relative path listed twice reached `docs/docs`.
        Ok(entries)
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _is_dir) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("File '{}' not found", filename)))?;

        kdrive_log(&format!("Downloading file {} (id={})", filename, file_id));

        let url = self.api_url_v2(&format!("/files/{}/download", file_id));
        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Download failed", Some(status), &body));
        }

        // KD-002: Streaming download: write chunks progressively instead of buffering in RAM
        // KD-005: Call progress callback with bytes_written/total_size
        use futures_util::StreamExt;

        let total_size = resp.content_length().unwrap_or(0);
        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let mut downloaded: u64 = 0;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(format!("Download stream error: {}", e))
            })?;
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

        kdrive_log(&format!("Downloaded {} ({} bytes)", filename, downloaded));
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
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _is_dir) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("File '{}' not found", filename)))?;

        let url = self.api_url_v2(&format!("/files/{}/download", file_id));
        let auth = self.auth_header()?;

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "kdrive",
                self.api_base(),
                &self.config.drive_id,
                &file_id.to_string(),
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
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("File '{}' not found", filename)))?;

        let url = self.api_url_v2(&format!("/files/{}/download", file_id));
        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Download failed", Some(status), &body));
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
        self.finish_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        // Exact: an upload with `conflict=version` into a folder of another
        // case would add a version to a file the caller never named.
        let parent_id = self.resolve_folder_id_exact(parent_path).await?;

        // KD-001: Stream file instead of reading entire file into RAM
        let file_meta = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let file_size = file_meta.len();
        kdrive_log(&format!(
            "Uploading {} ({} bytes) to folder {}",
            filename, file_size, parent_id
        ));

        // KD-008: Removed preemptive delete: use conflict=version to let the API
        // create a new version atomically. This prevents data loss if the upload fails.

        // The body reports the bytes as they go out; 100 percent waits for
        // kDrive's parsed answer (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
        progress.start();

        let last_modified = kdrive_modified_secs(local_path);

        if file_size > KDRIVE_CHUNK_SIZE {
            return self
                .upload_in_chunks(
                    local_path,
                    parent_id,
                    parent_path,
                    filename,
                    file_size,
                    &progress,
                )
                .await;
        }

        let base_url = self.api_url_v3("/upload");
        let url =
            format!(
            "{}?directory_id={}&file_name={}&total_size={}&last_modified_at={}&conflict=version",
            base_url, parent_id,
            urlencoding::encode(filename),
            file_size, last_modified
        );

        // The executor no longer restarts this upload. The file is opened
        // once and each attempt streams that cursor. A connection refusal
        // before any byte is sent, and an HTTP 429, are retried.
        let auth = self.auth_header()?;
        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let cursor = super::upload_cursor::SharedUploadCursor::from_tokio(file).await;
        let client = self.client.clone();
        let reporter = &progress;
        let resp: reqwest::Response = super::http_retry::send_rebuilt_async(
            || {
                let cursor = cursor.clone();
                let auth = auth.clone();
                let client = client.clone();
                let url = url.clone();
                async move {
                    let body = cursor
                        .attempt_body(reporter, file_size)
                        .await
                        .map_err(ProviderError::IoError)?;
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
                    ProviderError::ConnectionFailed(format!("Upload request failed: {error}"))
                })
            },
            true,
        )
        .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            return Err(explain_root_refusal(
                api_failure("Upload failed", Some(status), &body_text),
                parent_path,
            ));
        }

        let _upload_resp: ApiResponse<UploadResponse> = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Parse upload response failed: {}", e))
        })?;

        // KD-005: 100 percent only after the successful, parsed answer.
        progress.complete();

        kdrive_log(&format!("Uploaded {} successfully", filename));
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, dir_name) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;
        let cache_new = self.is_cached_exactly(parent_path);

        kdrive_log(&format!(
            "Creating directory '{}' in folder {}",
            dir_name, parent_id
        ));

        let url = self.api_url_v3(&format!("/files/{}/directory", parent_id));
        let body_json = serde_json::json!({ "name": dir_name })
            .to_string()
            .into_bytes();
        let resp = self
            .post_with_retry(&url, "application/json", body_json)
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            // kDrive returns a non-success when the directory already exists. Map
            // that to AlreadyExists so re-creation is a no-op for callers that
            // expect it (the benchmark base dir across repeated runs, #368),
            // matching every other provider's mkdir contract. Prefer the
            // structured error code (checked on the `code` field only, so a folder
            // whose NAME contains "already_exist" cannot false-positive), and keep
            // a 409 Conflict status as a fallback.
            let code_says_exists = serde_json::from_str::<ApiResponse<serde_json::Value>>(&body)
                .ok()
                .and_then(|r| r.error)
                .and_then(|e| e.code)
                .map(|c| c.to_lowercase().contains("already_exist"))
                .unwrap_or(false);
            if status.as_u16() == 409 || code_says_exists {
                return Err(ProviderError::AlreadyExists(resolved));
            }
            return Err(explain_root_refusal(
                api_failure("Create directory failed", Some(status), &body),
                parent_path,
            ));
        }

        // Cache the new dir
        let api_resp: ApiResponse<KDriveFile> = resp.json().await.unwrap_or(ApiResponse {
            result: None,
            data: None,
            error: None,
        });
        if let (true, Some(file)) = (cache_new, api_resp.data) {
            self.cache_folder_seen(resolved, file.id, file.path);
        }

        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id_exact(parent_path).await?;

        let (file_id, _) = self
            .find_exact_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        kdrive_log(&format!("Deleting {} (id={})", filename, file_id));

        let url = self.api_url_v2(&format!("/files/{}", file_id));
        let sent = self.delete_with_retry(&url).await;
        // Whatever the answer, even none (a delete kDrive applied whose
        // answer was lost), the folder ids cached for the path and everything
        // under it may point at items now in the trash. Under every
        // capitalization: a folder lookup falls back to another case, so the
        // same folder can be cached under two spellings.
        super::forget_cached_subtree_ignoring_case(&mut self.dir_cache, &resolved);
        let resp = sent?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Delete failed", Some(status), &body));
        }

        Ok(())
    }

    /// One move to the destination folder under the new name. kDrive's move
    /// names no conflict behaviour, so the destination is looked up first
    /// and a taken one refused; a name taken since then is refused by kDrive
    /// (409) and reported as AlreadyExists too.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let resolved_from = self.resolve_path(from);
        let resolved_to = self.resolve_path(to);
        if resolved_from == resolved_to {
            return Ok(());
        }
        super::refuse_occupied_destination(self, &resolved_from, &resolved_to).await?;
        let (from_parent, from_name) = Self::split_path(&resolved_from);
        let (to_parent, to_name) = Self::split_path(&resolved_to);
        let from_parent_id = self.resolve_folder_id(from_parent).await?;

        let (file_id, _) = self
            .find_file_in_folder(from_parent_id, from_name)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", from_name)))?;

        // kDrive has no dedicated rename endpoint: use move to same/different parent with new name
        let to_parent_id = if from_parent == to_parent {
            from_parent_id
        } else {
            self.resolve_folder_id(to_parent).await?
        };

        let url = self.api_url_v3(&format!("/files/{}/move/{}", file_id, to_parent_id));
        let body_json = serde_json::json!({ "name": to_name })
            .to_string()
            .into_bytes();
        let sent = self
            .post_with_retry(&url, "application/json", body_json)
            .await;
        // Whatever the answer, even none (a move kDrive applied whose answer
        // was lost), the folder ids cached for either path and everything
        // under them may now point at a moved folder or at one in the trash
        // (the one a replace set aside): a later `put` into `/dst/sub` wrote
        // into the trashed folder. Under every capitalization, as in
        // `delete`.
        super::forget_cached_subtree_ignoring_case(&mut self.dir_cache, &resolved_from);
        super::forget_cached_subtree_ignoring_case(&mut self.dir_cache, &resolved_to);
        let resp = sent?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            // Only the error code that says the name is taken: a status or a
            // word in the body (a file named `conflict.txt`) says nothing of it.
            let code = serde_json::from_str::<ApiResponse<serde_json::Value>>(&body)
                .ok()
                .and_then(|r| r.error)
                .and_then(|e| e.code)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if code == "conflict_error" || code.contains("already_exist") {
                return Err(ProviderError::AlreadyExists(resolved_to));
            }
            return Err(api_failure("Rename failed", Some(status), &body));
        }

        Ok(())
    }

    /// kDrive's move has no documented overwrite, and the rename refuses the
    /// file a replace is meant to replace: the item at the destination is set
    /// aside, the source renamed in, and the one set aside deleted (into
    /// kDrive's trash), as on Koofr.
    ///
    /// Only an item of exactly that name is set aside and deleted: the
    /// lookups fall back to another letter case, and a replace onto `a.txt`
    /// beside only `A.txt` set `A.txt` aside and deleted it. Without one it
    /// is the rename, whose look before the move still refuses a name taken
    /// in another case.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (from, to) = (self.resolve_path(from), self.resolve_path(to));
        let (to_parent, to_name) = Self::split_path(&to);
        let to_parent_id = self.resolve_folder_id_exact(to_parent).await?;
        if self
            .find_exact_in_folder(to_parent_id, to_name)
            .await?
            .is_none()
        {
            return self.rename(&from, &to).await;
        }
        super::replace_by_setting_aside(self, &from, &to).await
    }

    /// No: a replace sets the old item aside, so the name is empty for a
    /// moment, and the callers that need a one-step replace refuse before
    /// they write anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    /// Yes: the replace above renames the item at the destination aside,
    /// moves the new one in, and only then deletes the old one, which is
    /// what an edit's non-atomic opt-in needs.
    fn replace_sets_aside(&self) -> bool {
        true
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        // `list` moves this session into the listed folder; the check must
        // not, or the delete and every later relative path would resolve
        // from inside the folder being removed (CodeRabbit on #979).
        let saved_current_path = self.current_path.clone();
        let saved_current_file_id = self.current_file_id;
        let checked = self.refuse_non_empty_dir(path).await;
        self.current_path = saved_current_path;
        self.current_file_id = saved_current_file_id;
        checked?;
        self.delete(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // kDrive DELETE on a folder deletes it recursively (moves to trash)
        self.delete(path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // kDrive trash entries carry file_id and the folder they were
        // trashed from in metadata. Match by exact name among the items
        // trashed from the path's folder, resolved by exact names, and
        // dispatch to the inherent permanently_delete_trash helper: by name
        // alone, a purge of `/new/a.txt` could take a trashed `/old/a.txt`.
        // Ok(false) when nothing matches, or the folder is no longer there
        // to tell which item is this path; refused when several items of
        // that name were trashed from it.
        let resolved = self.resolve_path(path);
        let (parent_path, basename) = Self::split_path(&resolved);
        if basename.is_empty() {
            return Ok(false);
        }
        let parent_id = match self.resolve_folder_id_exact(parent_path).await {
            Ok(id) => id.to_string(),
            Err(ProviderError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let trashed = self.list_trash().await?;
        let matches: Vec<String> = trashed
            .iter()
            .filter(|e| e.metadata.get("parent_id") == Some(&parent_id))
            .filter(|e| e.name == basename)
            .filter_map(|e| e.metadata.get("file_id").cloned())
            .collect();
        match super::the_one_trashed_item(path, matches)? {
            Some(file_id) => {
                self.permanently_delete_trash(&file_id).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let resolved = self.resolve_path(path);
        if resolved == "/" {
            if !self.connected {
                return Err(ProviderError::NotConnected);
            }
            // The virtual root is not a child named "" in its own listing.
            // Verify the listing so authentication/server failures stay errors.
            // `list` moves the session into the listed folder; a probe must
            // not, or later relative paths would resolve from the root.
            let saved_current_path = self.current_path.clone();
            let saved_current_file_id = self.current_file_id;
            let listed = self.list("/").await;
            self.current_path = saved_current_path;
            self.current_file_id = saved_current_file_id;
            listed?;
            return Ok(RemoteEntry::directory("/".to_string(), "/".to_string()));
        }
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        self.entry_of_file_id(file_id, filename, resolved.clone())
            .await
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
        // REST API doesn't need keep-alive
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Infomaniak kDrive: Drive ID: {}",
            self.config.drive_id
        ))
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `/files/<id>/copy/<dest>` implementation lives
        // on `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let resolved_from = self.resolve_path(from);
        let resolved_to = self.resolve_path(to);
        let (from_parent, from_name) = Self::split_path(&resolved_from);
        let (to_parent, to_name) = Self::split_path(&resolved_to);
        let from_parent_id = self.resolve_folder_id(from_parent).await?;
        let to_parent_id = self.resolve_folder_id(to_parent).await?;

        let (file_id, _) = self
            .find_file_in_folder(from_parent_id, from_name)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", from_name)))?;

        let url = self.api_url_v3(&format!("/files/{}/copy/{}", file_id, to_parent_id));
        let body_json = serde_json::json!({ "name": to_name })
            .to_string()
            .into_bytes();
        super::copy_stop::stop_if_requested()?;
        let resp = self
            .post_with_retry(&url, "application/json", body_json)
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Copy failed", Some(status), &body));
        }

        Ok(())
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let url = self.api_url_v2("");
        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Quota failed: {}",
                sanitize_api_error(&body)
            )));
        }

        let api_resp: ApiResponse<DriveInfo> = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Parse quota response failed: {}", e))
        })?;

        let drive = api_resp.data.unwrap_or(DriveInfo {
            id: None,
            name: None,
            used_size: None,
            size: None,
        });

        let used = drive.used_size.unwrap_or(0).max(0) as u64;
        let total = drive.size.unwrap_or(0).max(0) as u64;

        Ok(StorageInfo {
            used,
            total,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    // ─── KD-006: Search via kDrive search API ─────────────────────────

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // The search API answers outside the folder or without the hit's real
        // path, and a caller acts on that path.
        super::find_by_walk(self, path, pattern).await
    }

    // ─── KD-007: Share links via kDrive link API ──────────────────────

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

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id_exact(parent_path).await?;

        let (file_id, _) = self
            .find_exact_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        let asked = super::AskedShareLink::of(&options)?;
        // kDrive keeps one link per file and refuses a second.
        if let Some(link) = self.current_share_link(file_id).await? {
            if link.access_blocked == Some(true) {
                return Err(super::share_link_in_the_way(
                    "kDrive",
                    "a share link that kDrive has blocked",
                ));
            }
            let stated = link.stated();
            if let Some(refusal) = stated.cannot_serve(&asked, "kDrive") {
                return Err(refusal);
            }
            return Ok(ShareLinkResult {
                url: link.url.ok_or_else(|| {
                    ProviderError::ServerError("No URL in share link response".to_string())
                })?,
                password: None,
                expires_at: stated.expiry(),
            });
        }

        let mut body_obj = serde_json::json!({
            "right": if asked.password { "password" } else { "public" },
            "can_download": true,
            "can_edit": asked.edit
        });
        if let Some(deadline) = asked.deadline {
            body_obj["valid_until"] = serde_json::json!(deadline.timestamp());
        }
        if let Some(pw) = options.sent_password() {
            body_obj["password"] = serde_json::json!(pw);
        }

        let url = self.api_url_v2(&format!("/files/{}/link", file_id));
        let body_bytes = body_obj.to_string().into_bytes();
        let resp = self
            .post_with_retry(&url, "application/json", body_bytes)
            .await?;

        // A refusal made no link, and one there by now is somebody else's.
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() || says_error(&body) {
            return Err(api_failure(
                "Create share link failed",
                Some(status),
                &super::share_link_refusal_text(&body, &options),
            ));
        }

        // kDrive said yes: from here the link exists, and it is handed out
        // only as kDrive states it, with all that was asked.
        let link = serde_json::from_str::<ApiResponse<ShareLinkData>>(&body)
            .ok()
            .and_then(|answer| answer.data);
        let stated = link.as_ref().map(ShareLinkData::stated).unwrap_or_default();
        match (link.and_then(|link| link.url), stated.lacks(&asked)) {
            (Some(url), None) => Ok(ShareLinkResult {
                url,
                password: None,
                expires_at: stated.expiry(),
            }),
            (url, lacking) => {
                let lacking = lacking.filter(|_| url.is_some()).unwrap_or("an address");
                let removed = self.delete_share_link(file_id).await;
                Err(super::share_link_refused("kDrive", lacking, removed))
            }
        }
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        let Some(link) = self.current_share_link(file_id).await? else {
            return Ok(vec![]);
        };
        let stated = link.stated();
        let created_at = link
            .created_at
            .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        Ok(link
            .url
            .map(|url| ShareLinkInfo {
                id: file_id.to_string(),
                url,
                created_at,
                expires_at: stated.expiry(),
                password_protected: stated.password,
                permissions: stated
                    .edit
                    .map(|edit| if edit { "edit" } else { "view" }.to_string()),
            })
            .into_iter()
            .collect())
    }

    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id_exact(parent_path).await?;

        let (file_id, _) = self
            .find_exact_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        self.delete_share_link(file_id).await
    }

    // ─── KD-009: File versioning via kDrive versions API ──────────────

    fn supports_versions(&self) -> bool {
        true
    }

    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        let resolved = self.resolve_path(path);
        super::forget_cached_ancestors(&mut self.dir_cache, &resolved);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        // Every page: the v3 listing answers a page at a time, with
        // `has_more` and the `cursor` to the next one beside `data`. A
        // listing cut at its first page would refuse a restore of an older
        // version as not listed.
        let base = self.api_url_v3(&format!("/files/{}/versions", file_id));
        let mut listed = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut budget = super::VersionListingBudget::default();
        loop {
            let url = match &cursor {
                Some(cursor) => format!("{base}?cursor={}", urlencoding::encode(cursor)),
                None => base.clone(),
            };
            let resp = self.get_with_retry(&url).await?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = super::version_listing_text(resp).await.unwrap_or_default();
                return Err(api_failure("List versions failed", Some(status), &body));
            }

            let text = super::version_listing_text(resp).await?;
            budget.count(text.len(), path)?;
            let page: VersionsPage = serde_json::from_str(&text).map_err(|e| {
                ProviderError::ServerError(format!(
                    "Parse versions response failed: {}",
                    super::json_parse_error(&e)
                ))
            })?;
            // A page without its versions is no page, and a page after the
            // first that does not say whether more follow cannot end the
            // listing: either would list the versions read so far as all.
            let continuation = cursor.is_some();
            let (data, has_more, next) = page.into_parts();
            let Some(data) = data else {
                return Err(ProviderError::ParseError(
                    "kDrive versions page came without its versions".into(),
                ));
            };
            if continuation && has_more.is_none() {
                return Err(ProviderError::ParseError(
                    "kDrive versions page did not say whether more follow".into(),
                ));
            }
            listed.extend(data);
            match (has_more, next) {
                (Some(true), Some(next)) if !next.is_empty() && seen.insert(next.clone()) => {
                    if seen.len() >= super::VERSION_LISTING_MAX_PAGES {
                        return Err(super::version_listing_too_long(path));
                    }
                    cursor = Some(next)
                }
                (Some(true), _) => {
                    return Err(ProviderError::ParseError(
                        "kDrive versions pagination did not advance".into(),
                    ))
                }
                _ => break,
            }
        }

        // The current row is the file whose versions were listed, read by
        // its id, not the path read again.
        let file = self
            .entry_of_file_id(file_id, filename, resolved.clone())
            .await?;
        Ok(versions_in_dialog_order(listed, &file, file_id, true))
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        super::forget_cached_ancestors(&mut self.dir_cache, &resolved);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id(parent_path).await?;

        let (file_id, _) = self
            .find_file_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        // A current row bound to what its listing saw is read only while
        // the file still shows it, before and after the body.
        let bound = super::bound_current_row_of(version_id);
        if let Some((listed, _)) = &bound {
            if *listed != file_id.to_string() {
                return Err(ProviderError::NotFound(format!(
                    "{path} is now another file (file id {file_id}): list its versions again"
                )));
            }
        }
        let listed_token = bound.map(|(_, token)| token);
        // A bare `current` is the file as it is now, read the same way as
        // its bound row: a whole body only.
        let label = if version_id == super::CURRENT_VERSION_ID || listed_token.is_some() {
            super::CURRENT_VERSION_ID
        } else {
            super::version_label_of_file(version_id, &file_id.to_string(), path)?
        };
        if label == super::CURRENT_VERSION_ID {
            if let Some(token) = &listed_token {
                let now = self
                    .entry_of_file_id(file_id, filename, resolved.clone())
                    .await?;
                if content_token(&now) != *token {
                    return Err(super::current_row_changed(path));
                }
            }
            // The listed current row: the file it was listed from, by its id.
            let url = self.api_url_v2(&format!("/files/{}/download", file_id));
            let resp = self.get_with_retry(&url).await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = super::version_listing_text(resp).await.unwrap_or_default();
                return Err(api_failure("Download failed", Some(status), &body));
            }
            if let Some(token) = &listed_token {
                let staged =
                    super::stage_bound_current_body(resp, local_path, "Download failed").await?;
                // Dropped uncommitted on a change: the destination stays.
                let now = self
                    .entry_of_file_id(file_id, filename, resolved.clone())
                    .await?;
                if content_token(&now) != *token {
                    return Err(super::current_row_changed(path));
                }
                return staged.commit().await.map_err(ProviderError::IoError);
            }
            return super::save_version_body(resp, local_path, "Download failed").await;
        }
        let url = self.api_url_v3(&format!("/files/{}/versions/{}/download", file_id, label));
        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = super::version_listing_text(resp).await.unwrap_or_default();
            return Err(api_failure("Download version failed", Some(status), &body));
        }

        // Stream version download to file
        use futures_util::StreamExt;

        super::require_whole_version_body(&resp, "Download version failed")?;
        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(format!(
                    "Version download error: {}",
                    e.without_url()
                ))
            })?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("Write error: {}", e)))?;
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        Ok(())
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if version_id == super::CURRENT_VERSION_ID
            || super::bound_current_row_of(version_id).is_some()
        {
            return Err(ProviderError::NotSupported(
                "This is already the current version".into(),
            ));
        }
        let resolved = self.resolve_path(path);
        super::forget_cached_ancestors(&mut self.dir_cache, &resolved);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_id = self.resolve_folder_id_exact(parent_path).await?;

        let (file_id, _) = self
            .find_exact_in_folder(parent_id, filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(format!("'{}' not found", filename)))?;

        let label = super::version_label_of_file(version_id, &file_id.to_string(), path)?;
        if label == super::CURRENT_VERSION_ID {
            return Err(ProviderError::NotSupported(
                "This is already the current version".into(),
            ));
        }
        let url = self.api_url_v3(&format!("/files/{}/versions/{}/restore", file_id, label));
        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        let resp = self
            .post_with_retry(&url, "application/json", vec![])
            .await
            .map_err(|e| super::sent_change_unconfirmed(e, &format!("the restore of {path}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            if let Some(unknown) =
                super::gateway_left_unknown(status, &format!("the restore of {path}"))
            {
                return Err(unknown);
            }
            let body = super::version_listing_text(resp).await.unwrap_or_default();
            return Err(api_failure("Restore version failed", Some(status), &body));
        }

        super::confirm_version_restored(self, path, Some(&selected)).await
    }

    // ─── KD-010: Trash management via kDrive trash API ────────────────

    fn transfer_optimization_hints(&self) -> TransferOptimizationHints {
        kdrive_transfer_hints()
    }

    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        ProviderTransferExecutorKind::HttpClonePool
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        u16::from(KDRIVE_CHUNK_PARALLEL)
    }

    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(Box::new(self.transfer_clone()))
    }

    async fn begin_multipart_upload(
        &mut self,
        remote_path: &str,
        total_size: u64,
        _content_type: Option<&str>,
        local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        // Exact, as `upload()`: `conflict=version` in a folder of another
        // case would add a version to a file the caller never named.
        let parent_id = self.resolve_folder_id_exact(parent_path).await?;
        let last_modified = match local_source_path {
            Some(path) => kdrive_modified_secs(path),
            None => chrono::Utc::now().timestamp().max(0) as u64,
        };
        let session = self
            .start_chunk_session(parent_id, parent_path, filename, total_size, last_modified)
            .await?;
        Ok(MultipartHandle {
            upload_id: session.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // A chunk is one POST of known length, hashed from the source on its own
    // pass, so the body streams one bounded window at a time.
    fn multipart_streams_part_body(&self) -> bool {
        true
    }

    async fn upload_part(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        data: Vec<u8>,
    ) -> Result<UploadedPart, ProviderError> {
        self.upload_part_body(handle, part_number, PartBody::owned(data))
            .await
    }

    async fn upload_part_body(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        body: PartBody,
    ) -> Result<UploadedPart, ProviderError> {
        let session = KDriveChunkSession::decode(&handle.upload_id)?;
        self.send_chunk(&session, part_number, body).await
    }

    async fn complete_multipart_upload(
        &mut self,
        handle: MultipartHandle,
        parts: Vec<UploadedPart>,
    ) -> Result<(), ProviderError> {
        let session = KDriveChunkSession::decode(&handle.upload_id)?;
        self.finish_chunk_session(&session, &parts).await
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        let session = KDriveChunkSession::decode(&handle.upload_id)?;
        self.cancel_chunk_session(&session).await
    }
}

// =============================================================================
// kDrive chunked upload session
// =============================================================================

/// Whether the cancel that followed another error actually closed the session.
enum SessionCleanup {
    /// kDrive confirmed the cancel, or the session was already gone.
    Confirmed,
    /// The cancel itself failed. The session may still be open.
    Unconfirmed,
}

fn cleanup_clause(cleanup: SessionCleanup) -> String {
    match cleanup {
        SessionCleanup::Confirmed => format!(
            "the session was cancelled; {}",
            super::MULTIPART_RESTART_UPLOAD_HINT
        ),
        SessionCleanup::Unconfirmed => {
            "the session cancellation could not be confirmed; the session may still be open"
                .to_string()
        }
    }
}

/// Cancels a session that `upload_in_chunks` still owns when the future is
/// dropped, which is how a Stop or a timeout leaves the direct upload.
/// Disarmed once finish may have been applied, and after an explicit cancel.
struct ChunkSessionGuard {
    provider: Option<KDriveProvider>,
    session: Option<KDriveChunkSession>,
    /// When set and `true`, finish has already been dispatched (after any
    /// limiter wait), so dropping the guard must NOT cancel the session.
    skip_when: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl ChunkSessionGuard {
    fn arm(provider: KDriveProvider, session: KDriveChunkSession) -> Self {
        Self {
            provider: Some(provider),
            session: Some(session),
            skip_when: None,
        }
    }

    fn skip_once(&mut self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.skip_when = Some(flag);
    }

    fn disarm(&mut self) {
        self.provider.take();
        self.session.take();
    }
}

impl Drop for ChunkSessionGuard {
    fn drop(&mut self) {
        if self
            .skip_when
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            self.provider.take();
            self.session.take();
            return;
        }
        let (Some(provider), Some(session)) = (self.provider.take(), self.session.take()) else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pending = std::sync::Arc::clone(&provider.pending_cancel);
        let task = handle.spawn(async move {
            let _ = provider.cancel_chunk_session(&session).await;
        });
        let mut guard = pending.lock().unwrap_or_else(|error| error.into_inner());
        guard.retain(|existing| !existing.is_finished());
        guard.push(task);
    }
}

impl KDriveProvider {
    /// Whether chunks may go to `upload_url`: every chunk carries the API
    /// token, so only HTTPS on an Infomaniak host, with no user part.
    fn chunk_host_allowed(&self, upload_url: &str) -> bool {
        #[cfg(test)]
        if let Some(base) = &self.api_base_override {
            if upload_url == base || upload_url.starts_with(&format!("{base}/")) {
                return true;
            }
        }
        let Ok(url) = reqwest::Url::parse(upload_url) else {
            return false;
        };
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some_and(|host| {
                let host = host.to_ascii_lowercase();
                host == "infomaniak.com" || host.ends_with(".infomaniak.com")
            })
    }

    /// A session acknowledgement is a small JSON envelope. This is not the
    /// download cap: a finish body past it stays unread, and the caller
    /// leaves that finish unconfirmed.
    const ACK_MAX_BYTES: u64 = 64 * 1024;

    /// Read a kDrive answer up to [`ACK_MAX_BYTES`](Self::ACK_MAX_BYTES).
    async fn answer_text(resp: reqwest::Response) -> Result<String, ProviderError> {
        let bytes = super::response_bytes_with_limit(resp, Self::ACK_MAX_BYTES).await?;
        String::from_utf8(bytes).map_err(|_| {
            ProviderError::ServerError(
                "Read kDrive answer failed: the body is not UTF-8".to_string(),
            )
        })
    }

    /// The `data` of a kDrive answer whose `result` is exactly `"success"`.
    /// A missing result, any other result, or an `error` object is `None`:
    /// a finish that only looks complete must stay unconfirmed.
    fn answer_data<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
        serde_json::from_str::<ApiResponse<T>>(text)
            .ok()
            .filter(|r| r.result.as_deref() == Some("success") && r.error.is_none())
            .and_then(|r| r.data)
    }

    /// Open a session for `file_name` in the folder `parent_id` (at
    /// `parent_path`), for `total` bytes dated `last_modified`, with the same
    /// `conflict=version` as the single POST.
    async fn start_chunk_session(
        &self,
        parent_id: i64,
        parent_path: &str,
        file_name: &str,
        total: u64,
        last_modified: u64,
    ) -> Result<KDriveChunkSession, ProviderError> {
        let part = kdrive_session_chunk(total)?;
        let request = serde_json::json!({
            "conflict": "version",
            "directory_id": parent_id.to_string(),
            "file_name": file_name,
            "last_modified_at": last_modified.to_string(),
            "total_chunks": kdrive_chunk_count(total, part),
            "total_size": total,
        });
        let url = self.api_url_v3("/upload/session/start");
        let resp = self
            .post_with_retry(&url, "application/json", request.to_string().into_bytes())
            .await?;
        let status = resp.status();
        let text = Self::answer_text(resp).await?;
        let started = match Self::answer_data::<SessionStarted>(&text) {
            Some(started) if status.is_success() => started,
            _ => {
                return Err(explain_root_refusal(
                    session_failure("Upload session start failed", status, &text),
                    parent_path,
                ))
            }
        };
        let session = KDriveChunkSession {
            token: started.token,
            upload_url: started.upload_url.trim_end_matches('/').to_string(),
            part,
            total,
        };
        if !self.chunk_host_allowed(&session.upload_url) {
            self.drop_chunk_session(&session).await;
            return Err(ProviderError::TransferFailed(
                "kDrive named a chunk upload host that is not an HTTPS infomaniak.com address; no chunk was sent there".to_string(),
            ));
        }
        kdrive_log(&format!(
            "Upload session for {} ({} bytes, {} chunks of {})",
            file_name,
            total,
            kdrive_chunk_count(total, part),
            part
        ));
        Ok(session)
    }

    /// Send chunk `number` of `session`. Its XXH3 is computed from the source
    /// and compared with the one kDrive reports for the bytes it received: a
    /// difference is an error, never retried as a network failure.
    async fn send_chunk(
        &self,
        session: &KDriveChunkSession,
        number: u32,
        body: PartBody,
    ) -> Result<UploadedPart, ProviderError> {
        let len = kdrive_chunk_len(session.total, number, session.part)?;
        if body.len() != len {
            return Err(ProviderError::TransferFailed(format!(
                "kDrive chunk {number} holds {} bytes, its session expects {len}",
                body.len()
            )));
        }
        if !self.chunk_host_allowed(&session.upload_url) {
            return Err(ProviderError::TransferFailed(
                "The kDrive chunk upload host is not an HTTPS infomaniak.com address".to_string(),
            ));
        }
        // A chunk on disk is read twice, once here and once as the request
        // body: the hash must be in hand to check kDrive's receipt, and
        // holding the chunk in memory instead would cost up to a whole chunk
        // of RAM for each one in flight.
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        body.digest_with(|bytes| hasher.update(bytes)).await?;
        let sent = kdrive_hex(hasher.digest());

        let url = format!(
            "{}/3/drive/{}/upload/session/{}/chunk?chunk_number={number}&chunk_size={len}&with=hash",
            session.upload_url,
            self.config.drive_id,
            urlencoding::encode(&session.token),
        );
        let auth = self.auth_header()?;
        let client = self.chunk_client.clone();
        let resp = super::http_retry::send_rebuilt_async(
            || {
                let body = body.clone();
                let auth = auth.clone();
                let client = client.clone();
                let url = url.clone();
                async move {
                    Ok::<_, ProviderError>(
                        client
                            .post(&url)
                            .header(AUTHORIZATION, auth)
                            .header(CONTENT_TYPE, "application/octet-stream")
                            // A known length: kDrive refuses chunked encoding.
                            .header(reqwest::header::CONTENT_LENGTH, len.to_string())
                            .body(body.into_reqwest_body()),
                    )
                }
            },
            &HttpRetryConfig::default(),
            |error| {
                super::http_send_error(error, |error| {
                    ProviderError::ConnectionFailed(format!(
                        "Chunk {number} upload request failed: {}",
                        // The session token is in the chunk URL's path.
                        error.without_url()
                    ))
                })
            },
            true,
        )
        .await?;
        let status = resp.status();
        let text = Self::answer_text(resp).await?;
        let received = match Self::answer_data::<ChunkReceived>(&text) {
            Some(received) if status.is_success() => received,
            _ => {
                return Err(session_failure(
                    &format!("Chunk {number} upload failed"),
                    status,
                    &text,
                ))
            }
        };
        // A 200 with no usable hash is not a receipt: the caller would count
        // those bytes as confirmed. Missing and unusable are the same failure,
        // and the session is cancelled by the caller.
        let Some((read, _)) = received.hash.as_deref().and_then(kdrive_parse_hash) else {
            return Err(ProviderError::TransferFailed(format!(
                "kDrive acknowledged chunk {number} without a hash AeroFTP can check"
            )));
        };
        if read != sent {
            return Err(ProviderError::TransferFailed(format!(
                "kDrive received chunk {number} altered: AeroFTP sent XXH3 {sent}, kDrive read {read}"
            )));
        }
        Ok(UploadedPart {
            part_number: number,
            etag: sent,
        })
    }

    /// Close `session` once every chunk is in, then compare the hash kDrive
    /// stored with the one the chunks sent make. A file that does not match
    /// is moved to the kDrive trash: `conflict=version` would otherwise keep
    /// the altered bytes as the file's current version. The trash takes the
    /// whole file, its earlier versions included, as rclone does: AeroFTP
    /// does not read which version was current before the upload, so it
    /// does not guess one to restore, and in the trash every version stays
    /// recoverable.
    ///
    /// A session that is refused before it closes (receipts that do not
    /// cover each chunk once, a finish kDrive turns down) is cancelled here,
    /// so neither caller leaves it open.
    async fn finish_chunk_session(
        &self,
        session: &KDriveChunkSession,
        parts: &[UploadedPart],
    ) -> Result<(), ProviderError> {
        const FINISH: &str = "The kDrive upload session finish";
        let count = kdrive_chunk_count(session.total, session.part);
        // The transfer graph may hand the receipts in the order the chunks
        // completed; kDrive assembles the file by chunk number, so they are
        // read in that order, and each number must appear once.
        let mut parts = parts.to_vec();
        parts.sort_by_key(|part| part.part_number);
        let each_once = parts.len() as u64 == count
            && parts
                .iter()
                .enumerate()
                .all(|(index, part)| u64::from(part.part_number) == index as u64 + 1);
        if !each_once {
            let cleanup = self.drop_chunk_session(session).await;
            return Err(ProviderError::TransferFailed(format!(
                "kDrive session of {count} chunks: {} receipts, not one for each chunk; {}",
                parts.len(),
                cleanup_clause(cleanup)
            )));
        }
        let url = self.api_url_v3(&format!(
            "/upload/session/{}/finish",
            urlencoding::encode(&session.token)
        ));
        // Sent again only where kDrive certainly did not take it: a refused
        // connection, which sent nothing, and a 429, an explicit refusal
        // (after `Retry-After`, paying the shared request toll). Any other
        // failure may come after kDrive closed the session, and a second
        // finish would then meet a closed session and report a written file
        // as failed without comparing it.
        let auth = self.auth_header()?;
        // Where the limiter waits in production: before the builder runs, so
        // before anything marks the finish as dispatched.
        #[cfg(test)]
        if let Some(gate) = &self.pre_finish_gate {
            gate.0.notify_one();
            gate.1.notified().await;
        }
        let finish_in_flight = std::sync::Arc::clone(&self.finish_in_flight);
        let batch_finish_dispatched = std::sync::Arc::clone(&self.batch_finish_dispatched);
        let marks = (
            std::sync::Arc::clone(&self.finish_in_flight),
            std::sync::Arc::clone(&self.batch_finish_dispatched),
        );
        // A refused finish waits to be sent again: nothing is on its way then.
        let refused = move || {
            marks.0.store(false, std::sync::atomic::Ordering::SeqCst);
            if let Some(flag) = marks.1.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        };
        let on_refusal = refused.clone();
        let config = HttpRetryConfig::default();
        let send = super::http_retry::send_rebuilt_on_connect_failure(
            || {
                // Runs AFTER `tpslimit::maybe_acquire().await`, right before
                // the HTTP finish request is dispatched on the wire.
                finish_in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(flag) = batch_finish_dispatched
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok::<_, reqwest::Error>(
                    self.client
                        .post(&url)
                        .header(AUTHORIZATION, auth.clone())
                        .header(CONTENT_TYPE, "application/json")
                        .body(Vec::new()),
                )
            },
            &config,
            |e| e,
        );
        let sent = super::http_retry::telling_refusals(on_refusal, send).await;
        let resp = match sent {
            Ok(resp) => resp,
            Err(e) => {
                // Without the URL: the session token is in its path.
                let error = super::change_send_error(e, FINISH);
                if !super::was_applied(&error) {
                    refused();
                    let mut refusal_guard = ChunkSessionGuard::arm(self.clone(), session.clone());
                    let cleanup = self.drop_chunk_session(session).await;
                    refusal_guard.disarm();
                    if matches!(cleanup, SessionCleanup::Confirmed) {
                        return Err(ProviderError::TransferFailed(format!(
                            "{error}; {}",
                            cleanup_clause(cleanup)
                        )));
                    }
                }
                return Err(error);
            }
        };
        let status = resp.status();
        // Every 5xx, 500 included, is an answer that does not say whether
        // kDrive closed the session. Do not read the body and do not cancel:
        // a cancel could undo a file the finish already stored.
        if status.is_server_error() {
            return Err(super::applied_unconfirmed(format!(
                "{FINISH} was answered {status}, which does not say whether it was applied: list its versions again before trying again"
            )));
        }
        // Refused for good: a Stop while the answer is read and the session is
        // cancelled is a cancellation, not an upload that may be there.
        if !status.is_success() {
            refused();
        }
        let text = match Self::answer_text(resp).await {
            Ok(text) => text,
            Err(_) if status.is_success() => {
                return Err(super::applied_unconfirmed(format!(
                    "{FINISH} was answered {status}, but its body could not be read: list its versions again before trying again"
                )));
            }
            Err(_) => {
                let mut refusal_guard = ChunkSessionGuard::arm(self.clone(), session.clone());
                let cleanup = self.drop_chunk_session(session).await;
                refusal_guard.disarm();
                return Err(ProviderError::TransferFailed(format!(
                    "Upload session finish failed ({status}); {}",
                    cleanup_clause(cleanup)
                )));
            }
        };
        if !status.is_success() {
            let mut refusal_guard = ChunkSessionGuard::arm(self.clone(), session.clone());
            let cleanup = self.drop_chunk_session(session).await;
            refusal_guard.disarm();
            // Two copies of one chunk that differ (seen live on 2026-12-11,
            // kDrive refuses the finish): the part was sent again after the
            // local file changed, or after a first copy arrived altered.
            // Only this exact description is read. Any other text can echo
            // the session token, so it stays out of the error.
            let error = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .map(|v| v["error"].clone())
                .unwrap_or_default();
            if error["code"].as_str() == Some("upload_error")
                && error["description"].as_str()
                    == Some("Some chunk with the same id do not have the same hash")
            {
                return Err(ProviderError::TransferFailed(format!(
                    "Two copies of one chunk differed, so kDrive refused the upload ({status}) and {}: the local file changed while it was being sent, or an earlier copy arrived altered; send the file again",
                    cleanup_clause(cleanup)
                )));
            }
            let named = match session_error_code(&text) {
                Some(code) => format!("Upload session finish failed ({status}, {code})"),
                None => format!("Upload session finish failed ({status})"),
            };
            return Err(ProviderError::TransferFailed(format!(
                "{named}; {}",
                cleanup_clause(cleanup)
            )));
        }
        let Some(finished) = Self::answer_data::<SessionFinished>(&text) else {
            return Err(super::applied_unconfirmed(format!(
                "{FINISH} was accepted ({status}), but its answer names no file: list the folder again before trying again"
            )));
        };
        // An empty hash is the same as none: kDrive's finish sometimes
        // returns "" and the hash is on the file endpoint (rclone looks it
        // up the same way). A hash read afterwards is not bound to this
        // session's version, so a mismatch there must not delete the file.
        let inline = finished
            .file
            .hash
            .as_deref()
            .map(str::trim)
            .filter(|hash| !hash.is_empty())
            .map(str::to_string);
        let from_finish = inline.is_some();
        let stored = match inline {
            Some(hash) => Some(hash),
            None => self.stored_hash(finished.file.id).await,
        };
        let Some((stored, nested)) = stored.as_deref().and_then(kdrive_parse_hash) else {
            kdrive_log(&format!(
                "Upload session finished, file {} not compared: kDrive gave no hash AeroFTP can read",
                finished.file.id
            ));
            return Ok(());
        };
        let chunk_hashes: Vec<String> = parts.iter().map(|part| part.etag.clone()).collect();
        let expected = if nested {
            kdrive_nested_hash(&chunk_hashes)
        } else if chunk_hashes.len() == 1 {
            chunk_hashes[0].clone()
        } else {
            kdrive_log(&format!(
                "Upload session finished, file {} not compared: a plain hash for {} chunks",
                finished.file.id,
                chunk_hashes.len()
            ));
            return Ok(());
        };
        if expected == stored {
            return Ok(());
        }
        if !from_finish {
            return Err(ProviderError::TransferFailed(format!(
                "kDrive's stored hash {stored} does not match the chunks sent ({expected}), and that hash was read after the finish, so it may belong to a later version: the file was left in place; {}",
                super::MULTIPART_RESTART_UPLOAD_HINT
            )));
        }
        enum TrashOutcome {
            Confirmed,
            Refused,
            Unknown,
        }
        let trash = self.api_url_v2(&format!("/files/{}", finished.file.id));
        let trash_outcome = match self.delete_with_retry(&trash).await {
            Ok(resp) if resp.status().is_success() => match Self::answer_text(resp).await {
                // HTTP 200 with `result: error` left the file where it is.
                // Only the documented success envelope confirms the trash;
                // an unreadable or ambiguous body leaves the outcome unknown.
                Ok(text) if Self::answer_data::<serde_json::Value>(&text).is_some() => {
                    TrashOutcome::Confirmed
                }
                Ok(text)
                    if serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|v| {
                            v.get("result")
                                .and_then(|r| r.as_str())
                                .map(|s| s == "error")
                        })
                        .unwrap_or(false) =>
                {
                    TrashOutcome::Refused
                }
                Ok(_) | Err(_) => TrashOutcome::Unknown,
            },
            Ok(resp)
                if resp.status().is_client_error()
                    && resp.status() != reqwest::StatusCode::NOT_FOUND =>
            {
                kdrive_log(&format!(
                    "Moving the altered upload to the trash failed ({})",
                    resp.status()
                ));
                TrashOutcome::Refused
            }
            Ok(resp) => {
                kdrive_log(&format!(
                    "Moving the altered upload to the trash could not be confirmed ({})",
                    resp.status()
                ));
                TrashOutcome::Unknown
            }
            Err(_) => {
                kdrive_log("Moving the altered upload to the trash could not be confirmed");
                TrashOutcome::Unknown
            }
        };
        match trash_outcome {
            TrashOutcome::Confirmed => Err(ProviderError::TransferFailed(format!(
                "kDrive stored the file with hash {stored}, the chunks sent make {expected}: the file was moved to the kDrive trash, with its earlier versions; {}",
                super::MULTIPART_RESTART_UPLOAD_HINT
            ))),
            TrashOutcome::Refused => Err(ProviderError::TransferFailed(format!(
                "kDrive stored the file with hash {stored}, the chunks sent make {expected}: the file was left in place because moving it to the trash failed; {}",
                super::MULTIPART_RESTART_UPLOAD_HINT
            ))),
            TrashOutcome::Unknown => Err(ProviderError::TransferFailed(format!(
                "kDrive stored the file with hash {stored}, the chunks sent make {expected}: moving it to the trash could not be confirmed: check both the destination folder and the kDrive trash; {}",
                super::MULTIPART_RESTART_UPLOAD_HINT
            ))),
        }
    }

    /// The hash kDrive keeps for file `file_id`, `None` when it cannot say.
    async fn stored_hash(&self, file_id: i64) -> Option<String> {
        let url = self.api_url_v2(&format!("/files/{file_id}/hash"));
        let resp = self.get_with_retry(&url).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let text = Self::answer_text(resp).await.ok()?;
        Self::answer_data::<FileHash>(&text).and_then(|data| data.hash)
    }

    /// Cancel `session` (v2, as the API has it).
    async fn cancel_chunk_session(
        &self,
        session: &KDriveChunkSession,
    ) -> Result<(), ProviderError> {
        let url = self.api_url_v2(&format!(
            "/upload/session/{}",
            urlencoding::encode(&session.token)
        ));
        let resp = self.delete_with_retry(&url).await?;
        let status = resp.status();
        // A 2xx can still say `result: error`. Treating that as a confirmed
        // cancel would tell the caller the session is gone while it is open.
        // A success body that cannot be read does not prove the cancel either.
        let text = match Self::answer_text(resp).await {
            Ok(text) => text,
            Err(_) if status.is_success() => {
                return Err(session_failure("Upload session cancel failed", status, ""));
            }
            Err(_) => String::new(),
        };
        if status.is_success() {
            // Require a positive `result: "success"` envelope. A gateway page
            // or empty JSON `{}` does not confirm closure.
            let Some(parsed) = serde_json::from_str::<serde_json::Value>(&text).ok() else {
                return Err(session_failure("Upload session cancel failed", status, ""));
            };
            let result_success =
                parsed.get("result").and_then(|result| result.as_str()) == Some("success");
            if !result_success {
                return Err(session_failure(
                    "Upload session cancel failed",
                    status,
                    &text,
                ));
            }
            return Ok(());
        }
        // A session kDrive no longer knows is cancelled already: the finish
        // cancels a session it refuses, and the transfer graph then aborts
        // the same upload again. kDrive answers that cancel 400
        // `invalid_upload_token_error` (seen live on 2026-12-11).
        let code = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["error"]["code"].as_str().map(str::to_string));
        if code.as_deref() == Some("invalid_upload_token_error") {
            kdrive_log("Upload session already gone when cancelled");
            return Ok(());
        }
        Err(session_failure(
            "Upload session cancel failed",
            status,
            &text,
        ))
    }

    /// Cancel `session` after another error, which stays the one reported.
    /// The cancel's own text is not logged: it can carry the session URL.
    async fn drop_chunk_session(&self, session: &KDriveChunkSession) -> SessionCleanup {
        match super::copy_stop::finish_anyway(self.cancel_chunk_session(session)).await {
            Ok(()) => SessionCleanup::Confirmed,
            Err(_) => {
                kdrive_log("Upload session cancellation could not be confirmed after an error");
                SessionCleanup::Unconfirmed
            }
        }
    }

    /// `upload()` of a file larger than one chunk: the session the transfer
    /// graph drives, one chunk after another, cancelled when a chunk fails.
    ///
    /// The file is opened once. A later `disk_slice` would reopen the path,
    /// so a replace of that path between chunks would publish a mixture whose
    /// per-chunk hashes still match. The graph path keeps its own source check.
    async fn upload_in_chunks(
        &self,
        local_path: &str,
        parent_id: i64,
        parent_path: &str,
        file_name: &str,
        planned_size: u64,
        progress: &super::upload_progress::UploadProgress,
    ) -> Result<(), ProviderError> {
        use tokio::io::AsyncReadExt;
        // Observe size, mtime, and file identity from one open handle BEFORE
        // starting the upload session, and verify both the open handle and the
        // path before committing (`finish_chunk_session`), per UploadSource.
        let (source, mut file) =
            super::upload_source::UploadSource::observe_open(local_path).await?;
        source.ensure_size(planned_size, "kDrive chunked upload")?;
        let total = source.size();
        let last_modified = source
            .modified()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.finish_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let session = self
            .start_chunk_session(parent_id, parent_path, file_name, total, last_modified)
            .await?;
        let mut guard = ChunkSessionGuard::arm(self.clone(), session.clone());
        let count = kdrive_chunk_count(total, session.part);
        let mut parts = Vec::with_capacity(count as usize);
        let mut sent = 0u64;
        for number in 1..=count as u32 {
            let len = match kdrive_chunk_len(total, number, session.part) {
                Ok(len) => len,
                Err(error) => {
                    let _ = self.drop_chunk_session(&session).await;
                    guard.disarm();
                    return Err(error);
                }
            };
            let len_usize = match usize::try_from(len) {
                Ok(len) => len,
                Err(_) => {
                    let _ = self.drop_chunk_session(&session).await;
                    guard.disarm();
                    return Err(ProviderError::TransferFailed(format!(
                        "kDrive chunk {number} of {len} bytes does not fit in memory"
                    )));
                }
            };
            let mut buf = vec![0u8; len_usize];
            if let Err(error) = file.read_exact(&mut buf).await {
                let _ = self.drop_chunk_session(&session).await;
                guard.disarm();
                return Err(ProviderError::IoError(error));
            }
            match self
                .send_chunk(&session, number, PartBody::owned(buf))
                .await
            {
                Ok(part) => {
                    parts.push(part);
                    sent += len;
                    // Once per chunk: the count is of bytes kDrive confirmed
                    // with a matching hash, not of bytes handed to the socket,
                    // which a failed chunk would have to take back.
                    progress.report(sent);
                }
                Err(error) => {
                    let _ = self.drop_chunk_session(&session).await;
                    guard.disarm();
                    return Err(error);
                }
            }
        }
        // Verify the source file did not change on disk (neither through the
        // open handle nor by path replacement) BEFORE arming finish_in_flight
        // and sending `finish_chunk_session`. On any mismatch, cancel the
        // session and refuse commit.
        let source_check = match source
            .ensure_handle_unchanged(&file, "kDrive chunked upload")
            .await
        {
            Ok(()) => {
                drop(file);
                source.ensure_unchanged("kDrive chunked upload").await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = source_check {
            let _ = self.drop_chunk_session(&session).await;
            guard.disarm();
            return Err(error);
        }
        // Keep the guard armed through any request-limiter wait before finish
        // is actually sent: `finish_chunk_session` flips `finish_in_flight`
        // inside its `build` closure right after `tpslimit::maybe_acquire()`.
        guard.skip_once(std::sync::Arc::clone(&self.finish_in_flight));
        let finish_result = self.finish_chunk_session(&session, &parts).await;
        guard.disarm();
        match &finish_result {
            Ok(()) => {
                self.finish_in_flight
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
            Err(err) if !super::was_applied(err) => {
                self.finish_in_flight
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
            Err(_) => {}
        }
        finish_result?;
        // 100 percent only after kDrive has closed the session.
        progress.complete();
        kdrive_log(&format!("Uploaded {} in {} chunks", file_name, count));
        Ok(())
    }
}

// =============================================================================
// kDrive Trash Management (KD-010)
// =============================================================================

impl KDriveProvider {
    /// The entry of the file `file_id` (`GET /files/{id}`), named `filename`
    /// at `resolved`: read by id, so it is the file a lookup found and not
    /// whatever the path holds by the time of the read.
    async fn entry_of_file_id(
        &self,
        file_id: i64,
        filename: &str,
        resolved: String,
    ) -> Result<RemoteEntry, ProviderError> {
        let url = self.api_url_v3(&format!("/files/{}", file_id));
        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = super::version_listing_text(resp).await.unwrap_or_default();
            return Err(api_failure("Stat failed", Some(status), &body));
        }

        let text = super::version_listing_text(resp).await?;
        let api_resp: ApiResponse<KDriveFile> = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ServerError(format!(
                "Parse stat response failed: {}",
                super::json_parse_error(&e)
            ))
        })?;

        let file = api_resp.data.ok_or_else(|| {
            ProviderError::ParseError(format!(
                "Missing metadata for '{}' after a successful lookup",
                filename
            ))
        })?;

        let is_dir = file.file_type.as_deref() == Some("dir");
        let size = file.size.unwrap_or(0).max(0) as u64;
        let modified = file.last_modified.map(|ts| {
            chrono::DateTime::from_timestamp(ts, 0)
                .unwrap_or_default()
                .format("%Y-%m-%d %H:%M:%SZ")
                .to_string()
        });

        Ok(RemoteEntry {
            name: file.name.unwrap_or_else(|| filename.to_string()),
            path: resolved,
            is_dir,
            size,
            modified,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            metadata: HashMap::new(),
            mime_type: None,
        })
    }

    /// List items in the kDrive trash.
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        // Every page is read: `delete_permanent` decides from this listing
        // whether the path has one trashed item, and a second item of the
        // name on a page never read would make the first look like the only
        // one. A listing that does not end within `MAX_PAGES` is an error,
        // not a shorter trash.
        const MAX_PAGES: usize = 200;
        let mut files = Vec::new();
        let mut cursor: Option<String> = None;
        let mut complete = false;
        for _ in 0..MAX_PAGES {
            let mut url = self.api_url_v3("/trash");
            if let Some(cursor) = &cursor {
                url.push_str("?cursor=");
                url.push_str(&urlencoding::encode(cursor));
            }
            let resp = self.get_with_retry(&url).await?;

            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                return Err(api_failure("List trash failed", Some(status), &body));
            }

            let page: TrashListing = resp
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
            if let Some(error) = page.error {
                return Err(ProviderError::ServerError(sanitize_api_error(
                    &error.description.or(error.code).unwrap_or_default(),
                )));
            }

            files.extend(page.data);
            match (page.has_more, page.cursor) {
                // The same cursor again would read the same page for ever.
                (Some(true), Some(next)) if cursor.as_deref() == Some(next.as_str()) => {
                    return Err(ProviderError::ServerError(
                        "The trash listing announced more items under the cursor just read"
                            .to_string(),
                    ));
                }
                (Some(true), Some(next)) => cursor = Some(next),
                // More items announced with no way to reach them: not a
                // complete listing either.
                (Some(true), None) => {
                    return Err(ProviderError::ServerError(
                        "The trash listing announced more items without a cursor to read them"
                            .to_string(),
                    ));
                }
                (Some(false), _) => {
                    complete = true;
                    break;
                }
                // The field is documented as always present: a page without
                // it does not say whether the trash ends here.
                (None, _) => {
                    return Err(ProviderError::ServerError(
                        "The trash listing did not say whether more items follow".to_string(),
                    ));
                }
            }
        }
        if !complete {
            return Err(ProviderError::ServerError(format!(
                "The trash listing did not end within {MAX_PAGES} pages"
            )));
        }

        let entries = files
            .iter()
            .map(|f| {
                let name = f.name.clone().unwrap_or_else(|| f.id.to_string());
                let is_dir = f.file_type.as_deref() == Some("dir");
                let size = f.size.unwrap_or(0) as u64;
                let modified = f.last_modified.map(|ts| {
                    chrono::DateTime::from_timestamp(ts, 0)
                        .map(|dt| dt.to_rfc3339())
                        .unwrap_or_default()
                });

                let mut metadata = std::collections::HashMap::new();
                metadata.insert("file_id".to_string(), f.id.to_string());
                if let Some(parent) = f.parent_id {
                    metadata.insert("parent_id".to_string(), parent.to_string());
                }

                RemoteEntry {
                    name,
                    path: f.path.clone().unwrap_or_else(|| format!("/{}", f.id)),
                    is_dir,
                    size,
                    modified,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata,
                }
            })
            .collect();

        Ok(entries)
    }

    /// Restore a file or folder from the kDrive trash.
    pub async fn restore_from_trash(&mut self, file_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let url = format!(
            "{}/2/drive/{}/trash/{}/restore",
            self.api_base(),
            self.config.drive_id,
            file_id
        );
        let resp = self
            .post_with_retry(&url, "application/json", Vec::new())
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure(
                "Restore from trash failed",
                Some(status),
                &body,
            ));
        }

        tracing::info!("kDrive: restored item {} from trash", file_id);
        Ok(())
    }

    /// Permanently delete an item from the kDrive trash.
    pub async fn permanently_delete_trash(&mut self, file_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let url = format!(
            "{}/2/drive/{}/trash/{}",
            self.api_base(),
            self.config.drive_id,
            file_id
        );
        let resp = self.delete_with_retry(&url).await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Permanent delete failed", Some(status), &body));
        }

        tracing::info!("kDrive: permanently deleted item {} from trash", file_id);
        Ok(())
    }

    /// Empty the entire kDrive trash.
    pub async fn empty_trash(&mut self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let url = format!("{}/2/drive/{}/trash", self.api_base(), self.config.drive_id);
        let resp = self.delete_with_retry(&url).await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(api_failure("Empty trash failed", Some(status), &body));
        }

        tracing::info!("kDrive: trash emptied");
        Ok(())
    }
}

#[cfg(test)]
mod api_failure_tests {
    use super::*;
    use reqwest::StatusCode;

    // Bodies measured on 2026-09-22 against a real kDrive, writing in the root.
    const MKDIR_ROOT: &str = r#"{"result":"error","error":{"code":"permission_denied","description":"You do not have the required permissions"}}"#;
    const UPLOAD_ROOT: &str = r#"{"result":"error","error":{"code":"upload_destination_not_writable_error","description":"Upload destination not writable, please choose another destination"}}"#;

    #[test]
    fn a_refused_write_is_a_permission_error_with_kdrives_words() {
        let mkdir = api_failure(
            "Create directory failed",
            Some(StatusCode::BAD_REQUEST),
            MKDIR_ROOT,
        );
        match &mkdir {
            ProviderError::PermissionDenied(m) => {
                assert!(
                    m.contains("You do not have the required permissions"),
                    "{m}"
                );
                assert!(!m.contains("\"result\""), "raw JSON leaked: {m}");
            }
            other => panic!("a 400 permission_denied must not read as a server fault: {other:?}"),
        }
        let upload = api_failure("Upload failed", Some(StatusCode::FORBIDDEN), UPLOAD_ROOT);
        assert!(
            matches!(upload, ProviderError::PermissionDenied(_)),
            "{upload:?}"
        );
    }

    #[test]
    fn a_bare_403_is_a_refusal_even_without_a_readable_body() {
        let err = api_failure(
            "Download failed",
            Some(StatusCode::FORBIDDEN),
            "<html>Forbidden</html>",
        );
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
    }

    #[test]
    fn other_failures_stay_server_errors() {
        let busy = api_failure(
            "Upload failed",
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            r#"{"result":"error","error":{"code":"internal_error","description":"boom"}}"#,
        );
        assert!(matches!(busy, ProviderError::ServerError(_)), "{busy:?}");
        let not_json = api_failure("Stat failed", None, "<html>bad gateway</html>");
        assert!(
            matches!(not_json, ProviderError::ServerError(_)),
            "{not_json:?}"
        );
    }

    #[test]
    fn a_refusal_in_the_root_says_where_to_write() {
        let refused = api_failure("Upload failed", Some(StatusCode::FORBIDDEN), UPLOAD_ROOT);
        match explain_root_refusal(refused, "/") {
            ProviderError::PermissionDenied(m) => assert!(m.contains("Private"), "{m}"),
            other => panic!("{other:?}"),
        }
        // Below the root the server's own reason is kept.
        let refused = api_failure("Upload failed", Some(StatusCode::FORBIDDEN), UPLOAD_ROOT);
        match explain_root_refusal(refused, "/Private/shared-ro") {
            ProviderError::PermissionDenied(m) => {
                assert!(m.contains("not writable, please"), "{m}")
            }
            other => panic!("{other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = test_provider();
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::KDrive,
            "/opened",
            |path| provider.resolve_path(path),
        );
    }

    /// A versions page is read in both envelope shapes, with `has_more` and
    /// `cursor` beside `data` or nested inside it, so neither stops the
    /// listing at its first page.
    #[test]
    fn a_versions_page_is_read_flat_or_nested() {
        let version = r#"{"id":7,"file_id":42,"size":3,"created_at":1700000000}"#;
        for body in [
            format!(r#"{{"result":"success","data":[{version}],"has_more":true,"cursor":"c2"}}"#),
            format!(
                r#"{{"result":"success","data":{{"data":[{version}],"has_more":true,"cursor":"c2"}}}}"#
            ),
        ] {
            let page: super::VersionsPage = serde_json::from_str(&body).expect(&body);
            let (data, has_more, cursor) = page.into_parts();
            let data = data.expect(&body);
            assert_eq!(data.len(), 1, "{body}");
            assert_eq!(data[0].id, 7);
            assert_eq!(has_more, Some(true), "{body}");
            assert_eq!(cursor.as_deref(), Some("c2"), "{body}");
        }
    }

    #[tokio::test]
    async fn probe_contract_kdrive_root_is_not_a_missing_child() {
        let (mut provider, _) = provider_on_kdrive_root(false, None).await;
        assert!(!provider.list("/").await.unwrap().is_empty());
        let root = provider.stat("/").await.unwrap();
        assert!(root.is_dir);
        assert!(provider.exists("/").await.unwrap());
    }

    #[tokio::test]
    async fn probe_contract_kdrive_requires_metadata_after_a_successful_lookup() {
        let app =
            axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
                let data = if uri.path().ends_with("/files/1/files") {
                    serde_json::json!([{"id":11,"name":"target","type":"file","size":3}])
                } else {
                    serde_json::Value::Null
                };
                axum::Json(serde_json::json!({"result":"success","data":data}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = test_provider();
        p.api_base_override = Some(format!("http://{addr}"));
        p.connected = true;
        let outcome = p.exists("/target").await;
        server.abort();
        assert!(
            matches!(outcome, Err(ProviderError::ParseError(_))),
            "{outcome:?}"
        );
    }

    use super::*;

    /// Requested 265: a start folder that is missing, or is a file, connected
    /// at the root without a word, and the next write went there.
    #[tokio::test]
    async fn a_start_folder_that_does_not_open_refuses_the_connect() {
        let app =
            axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
                let data = if uri.path().ends_with("/files/1/files") {
                    serde_json::json!([
                        {"id": 7, "name": "target", "type": "dir", "path": "/target"},
                        {"id": 8, "name": "notes.txt", "type": "file", "size": 3},
                    ])
                } else {
                    serde_json::json!({"id": 987654, "name": "drive"})
                };
                axum::Json(serde_json::json!({"result": "success", "data": data}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let connect_at = |folder: &str| {
            let mut provider = test_provider();
            provider.api_base_override = Some(format!("http://{addr}"));
            provider.config.initial_path = Some(folder.to_string());
            async move {
                let outcome = provider.connect().await;
                (outcome, provider)
            }
        };
        let (opened, provider) = connect_at("/target").await;
        assert!(opened.is_ok(), "setup, a folder that is there: {opened:?}");
        assert_eq!(provider.current_file_id, 7, "setup");
        for folder in ["/missing", "/notes.txt"] {
            let (outcome, provider) = connect_at(folder).await;
            super::super::assert_start_folder_refused(&outcome, &provider, folder);
        }
    }

    /// kDrive's move has no documented overwrite, so there is no one-step
    /// replace. The answer is no, so the callers that need one (CLI `edit`, MCP
    /// `remote_edit`, the crypt marker paths) refuse before they write.
    #[tokio::test]
    async fn kdrive_does_not_claim_an_atomic_replace() {
        let mut p = test_provider();
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(p.replace_sets_aside());
    }

    #[test]
    fn drive_discovery_reads_numeric_or_string_current_account_id() {
        let numeric = serde_json::json!({
            "data": { "preferences": { "account": { "current_account_id": 45665 } } }
        });
        let string = serde_json::json!({
            "data": { "preferences": { "account": { "current_account_id": "45665" } } }
        });
        assert_eq!(KDriveProvider::profile_account_id(&numeric), Some(45665));
        assert_eq!(KDriveProvider::profile_account_id(&string), Some(45665));
    }

    /// #650. The payload is the one Infomaniak actually returned for a token
    /// carrying only the `drive` scope, captured live rather than composed
    /// here, because a message built to match the code proves nothing about
    /// what the server sends.
    ///
    /// The assertion is on the OUTCOME of `discovery_http_error`, not on the
    /// helper: what was broken is the sentence the user reads, and a test that
    /// called `missing_scope_hint` directly would stay green if the caller
    /// stopped consulting it.
    #[test]
    fn a_missing_scope_is_reported_as_something_the_user_can_fix() {
        let body = br#"{"result":"error","error":{"code":"all_scopes","description":"This method require this specific scope: \"user_info\"","context":{"scopes":["user_info"]}}}"#;
        let err = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            body,
            "Could not read the Infomaniak account profile",
        );
        let text = err.to_string();
        assert!(
            matches!(err, ProviderError::AuthenticationFailed(_)),
            "a refused scope is still an authentication failure: {err:?}"
        );
        assert!(
            text.contains("`user_info`"),
            "the scope the token is missing has to be named: {text}"
        );
        assert!(
            text.contains("manager.infomaniak.com"),
            "and where to add it: {text}"
        );
        assert!(
            !text.contains("all_scopes"),
            "the raw API error code is not what the user needs to read: {text}"
        );
    }

    /// The companion, so the hint cannot swallow every other failure: a body
    /// that is not a scope refusal still reports what the server said.
    #[test]
    fn an_ordinary_discovery_failure_keeps_the_server_text() {
        let body = br#"{"result":"error","error":{"code":"not_authorized","description":"Nope"}}"#;
        let text = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            body,
            "Could not list accessible kDrive accounts",
        )
        .to_string();
        assert!(text.contains("not_authorized"), "{text}");
        assert!(!text.contains("manager.infomaniak.com"), "{text}");
    }

    /// The subset that would otherwise slip back to the raw JSON: the code says
    /// `all_scopes` and the payload names no scope. Reported because the branch
    /// added a second condition, and a defect that returns for only some replies
    /// is harder to see than one that returns for all.
    #[test]
    fn a_scope_refusal_that_names_no_scope_still_says_what_to_do() {
        let body = br#"{"result":"error","error":{"code":"all_scopes","description":"Nope"}}"#;
        let text = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            body,
            "Could not read the Infomaniak account profile",
        )
        .to_string();
        assert!(text.contains("manager.infomaniak.com"), "{text}");
        assert!(text.contains("`user_info`"), "{text}");
    }

    /// A name that is empty or only spaces is not a name. Without the trim and
    /// the filter it survives `filter_map`, `scopes.is_empty()` stays false, and
    /// the message names a scope that is not there instead of falling back to
    /// guidance that would have been useful. Its own test rather than a block
    /// inside the one below, because that one reuses `text` and an assertion
    /// added in the middle silently measures the wrong message.
    #[test]
    fn a_blank_scope_name_is_no_name_at_all() {
        let blank = br#"{"error":{"code":"all_scopes","context":{"scopes":["","   "]}}}"#;
        let text = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            blank,
            "Could not read the Infomaniak account profile",
        )
        .to_string();
        assert!(
            text.contains("did not name"),
            "blank names are no names, so this is the unnamed case: {text}"
        );
        assert!(
            !text.contains("``"),
            "and no empty backticks reach the user: {text}"
        );
    }

    /// The scope names arrive in the response body, so the branch that prints
    /// them has to clean them exactly as the branch it replaced cleaned the
    /// body. Verified against the two things `sanitize_api_error` is for: a
    /// value carrying something secret-shaped, and an array long enough to
    /// produce an unbounded message.
    #[test]
    fn scope_names_from_the_body_are_cleaned_and_bounded() {
        // 20 characters or more after the prefix: the sanitiser's patterns have a
        // deliberate length floor so ordinary words are not redacted, and a
        // hand-picked short value silently exercises nothing. Checked against
        // `ai.rs`, which requires `{20,}`, rather than assumed.
        let leaky = br#"{"error":{"code":"all_scopes","context":{"scopes":["sk-AbCdEfGhIjKlMnOpQrStUvWxYz0123"]}}}"#;
        let text = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            leaky,
            "Could not read the Infomaniak account profile",
        )
        .to_string();
        assert!(
            !text.contains("sk-AbCdEfGhIjKlMnOpQrStUvWxYz0123"),
            "a secret-shaped scope name is redacted like any other body text: {text}"
        );

        let many = format!(
            r#"{{"error":{{"code":"all_scopes","context":{{"scopes":[{}]}}}}}}"#,
            (0..40)
                .map(|i| format!("\"scope_number_{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        let text = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            many.as_bytes(),
            "Could not read the Infomaniak account profile",
        )
        .to_string();
        assert!(text.contains("and 36 more"), "the list is bounded: {text}");

        // The property is that the message does not GROW with the array, not
        // that it fits under some number somebody picked. A fixed threshold
        // would pass or fail on the length of the surrounding prose, which is
        // not what is being defended.
        let few = format!(
            r#"{{"error":{{"code":"all_scopes","context":{{"scopes":[{}]}}}}}}"#,
            (0..4)
                .map(|i| format!("\"scope_number_{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        let short = KDriveProvider::discovery_http_error(
            reqwest::StatusCode::FORBIDDEN,
            few.as_bytes(),
            "Could not read the Infomaniak account profile",
        )
        .to_string();
        assert!(
            text.len() < short.len() + 24,
            "ten times the scopes must not mean a message ten times longer: {} against {}",
            text.len(),
            short.len()
        );
    }

    #[test]
    fn a_name_keeps_its_leading_and_trailing_spaces() {
        // A name with a leading or trailing space is a name of its own, and a
        // name of spaces only is not the current folder.
        assert_eq!(KDriveProvider::normalize_path("/ a"), "/ a");
        assert_eq!(KDriveProvider::normalize_path("/a /b "), "/a /b ");
        let mut p = test_provider();
        p.current_path = "/Cloud".to_string();
        assert_eq!(p.resolve_path("   "), "/Cloud/   ");
        assert_eq!(p.resolve_path(" a"), "/Cloud/ a");
        assert_eq!(p.resolve_path("/a "), "/a ");
        // A leading backslash is the root, as normalize_path reads it.
        assert_eq!(p.resolve_path("\\docs\\a "), "/docs/a ");
        assert_eq!(p.resolve_path("sub\\a"), "/Cloud/sub/a");
    }

    mod share_link_tests {
        use super::super::super::share_link_double::{
            count, refused_for, restricted, serve, Calls, PASSWORD,
        };
        use super::*;
        use serde_json::{json, Value};

        const LINK: &str = "/2/drive/987654/files/11/link";

        fn link(right: &str, valid_until: Value, edit: bool) -> Value {
            json!({
                "url": "https://kdrive.test/app/share/1/SecretKey", "file_id": 11,
                "right": right, "valid_until": valid_until, "created_at": 1798841689,
                "capabilities": { "can_edit": edit, "can_download": true },
            })
        }

        /// kDrive with the file `a.txt` (11) and at most one link on it, in
        /// the shape of the live answers of 2027-01-01. `strays` changes the
        /// link it makes.
        async fn kdrive(
            mut held: Option<Value>,
            strays: fn(&mut Value),
            delete_fails: bool,
        ) -> (KDriveProvider, Calls) {
            let (base, calls) = serve(move |method, asked, sent| {
                let ok = |data: &Value| {
                    (
                        200,
                        json!({ "result": "success", "data": data }).to_string(),
                    )
                };
                let error = |status: u16, code: &str, text: &str| {
                    let error = json!({ "code": code, "description": text });
                    (
                        status,
                        json!({ "result": "error", "error": error }).to_string(),
                    )
                };
                if asked != LINK {
                    return ok(&json!([{ "id": 11, "name": "a.txt", "type": "file", "size": 3 }]));
                }
                match (method, &held) {
                    ("GET", None) => error(404, "object_not_found", "Object not found"),
                    ("GET", Some(link)) if link["unread"] == true => error(200, "busy", "busy"),
                    ("GET", Some(link)) => ok(link),
                    ("POST", Some(_)) => error(400, "file_share_link_already_exists", "exists"),
                    ("POST", None) => {
                        let mut made = link(
                            sent["right"].as_str().unwrap(),
                            sent["valid_until"].clone(),
                            sent["can_edit"].as_bool().unwrap(),
                        );
                        strays(&mut made);
                        if made["rival"] == true {
                            held = Some(link("public", Value::Null, false));
                            return error(200, "file_share_link_already_exists", "exists");
                        }
                        if made["refused"] == true {
                            let text = format!("no plan for {}", sent["password"]);
                            return error(403, "forbidden", &text);
                        }
                        held = Some(made.clone());
                        ok(&made)
                    }
                    ("DELETE", _) if !delete_fails => {
                        held = None;
                        ok(&json!(true))
                    }
                    // A failure can also come as a 200, with the link there.
                    ("DELETE", Some(link)) if link["right"] == "password" => {
                        error(200, "broken", "broken")
                    }
                    _ => error(422, "broken", "broken"),
                }
            })
            .await;
            let mut provider = test_provider();
            provider.connected = true;
            provider.api_base_override = Some(base);
            (provider, calls)
        }

        #[tokio::test]
        async fn a_link_carries_what_was_asked_and_says_when_it_ends() {
            // Two minutes earlier than asked, as kDrive states it.
            let sooner = |link: &mut Value| {
                link["valid_until"] = (link["valid_until"].as_i64().unwrap() - 120).into();
            };
            let (mut kdrive, calls) = kdrive(None, sooner, false).await;
            let end = chrono::Utc::now() + chrono::Duration::days(7);
            let made = kdrive
                .create_share_link("/a.txt", restricted(Some("edit")))
                .await
                .expect("a link with all that was asked");
            assert!(made.url.ends_with("SecretKey"));
            let ends = made.expires_at.expect("the expiry kDrive states");
            let ends = chrono::DateTime::parse_from_rfc3339(&ends).expect(&ends);
            assert!(ends < end - chrono::Duration::seconds(90), "{ends}");
            assert_eq!(count(&calls, &format!("DELETE {LINK}")), 0);
        }

        /// It was handed out as the restricted link asked for, unread.
        #[tokio::test]
        async fn a_link_without_what_was_asked_is_removed_and_refused() {
            type Case = (Option<&'static str>, fn(&mut Value), &'static str);
            let cases: [Case; 7] = [
                (None, |link| link["right"] = "public".into(), "the password"),
                (None, |link| link["valid_until"] = Value::Null, "the expiry"),
                (
                    None,
                    |link| link["valid_until"] = 4_070_908_800_i64.into(),
                    "the expiry",
                ),
                (
                    Some("edit"),
                    |link| link["capabilities"]["can_edit"] = false.into(),
                    "edit access",
                ),
                (
                    None,
                    |link| link["capabilities"]["can_edit"] = true.into(),
                    "view-only access",
                ),
                (
                    None,
                    |link| link["capabilities"] = Value::Null,
                    "view-only access",
                ),
                (None, |link| link["url"] = Value::Null, "an address"),
            ];
            for (access, strays, lacking) in cases {
                for delete_fails in [false, true] {
                    let (mut kdrive, calls) = kdrive(None, strays, delete_fails).await;
                    let outcome = kdrive.create_share_link("/a.txt", restricted(access)).await;
                    let refused = refused_for(outcome, lacking);
                    assert_eq!(
                        refused.contains("remove it in kDrive"),
                        delete_fails,
                        "{refused}"
                    );
                    assert!(count(&calls, &format!("DELETE {LINK}")) >= 1, "{lacking}");
                }
            }
        }

        /// kDrive keeps one link per file: the one there is somebody's
        /// already, and is the answer only when it has what was asked.
        #[tokio::test]
        async fn an_existing_link_is_left_alone() {
            let soon = (chrono::Utc::now() + chrono::Duration::days(2)).timestamp();
            let plain = ShareLinkOptions::default;
            let edit = || ShareLinkOptions {
                permissions: Some("edit".into()),
                ..plain()
            };
            let week = || ShareLinkOptions {
                password: None,
                ..restricted(None)
            };
            let mut blocked = link("public", Value::Null, false);
            blocked["access_blocked"] = true.into();
            let refusals = [
                (blocked, plain(), "has blocked"),
                (
                    link("public", Value::Null, false),
                    restricted(None),
                    "the password",
                ),
                (
                    link("password", soon.into(), false),
                    restricted(None),
                    "may not be the one",
                ),
                (link("public", Value::Null, false), week(), "the expiry"),
                (
                    link("public", 4_070_908_800_i64.into(), false),
                    week(),
                    "the expiry",
                ),
                (link("public", Value::Null, false), edit(), "edit access"),
                (
                    link("public", Value::Null, true),
                    plain(),
                    "view-only access",
                ),
                (
                    link("public", 1_600_000_000_i64.into(), false),
                    plain(),
                    "has expired",
                ),
            ];
            let answers = [
                (link("public", Value::Null, false), plain()),
                (link("public", 0.into(), false), plain()),
                (link("public", soon.into(), false), week()),
                (link("password", soon.into(), false), week()),
                (link("public", Value::Null, true), edit()),
            ];
            let untouched = |calls: &Calls| {
                for call in ["DELETE", "POST", "PUT"] {
                    assert_eq!(count(calls, &format!("{call} {LINK}")), 0, "{call}");
                }
            };
            for (held, asked, why) in refusals {
                let (mut kdrive, calls) = kdrive(Some(held), |_| {}, false).await;
                refused_for(kdrive.create_share_link("/a.txt", asked).await, why);
                untouched(&calls);
            }
            for (held, asked) in answers {
                let ends = held["valid_until"].as_i64().filter(|at| *at > 0);
                let (mut kdrive, calls) = kdrive(Some(held), |_| {}, false).await;
                let same = kdrive.create_share_link("/a.txt", asked).await;
                let same = same.expect("the link there is");
                let stated = same.expires_at.map(|at| {
                    chrono::DateTime::parse_from_rfc3339(&at)
                        .expect(&at)
                        .timestamp()
                });
                assert_eq!(stated, ends);
                untouched(&calls);
            }
        }

        #[tokio::test]
        async fn the_list_shows_password_expiry_and_access() {
            let held = link("password", 4_070_908_800_i64.into(), true);
            let (mut kdrive, _) = kdrive(Some(held), |_| {}, false).await;
            let listed = kdrive.list_share_links("/a.txt").await.expect("listed");
            assert!(listed[0].password_protected);
            assert_eq!(
                listed[0].expires_at.as_deref(),
                Some("2099-01-01T00:00:00Z")
            );
            assert_eq!(listed[0].permissions.as_deref(), Some("edit"));
        }

        /// An error that came with a 200 was read as no link there, and as a
        /// link made without what was asked, to remove: with it went the one
        /// somebody else had just made.
        #[tokio::test]
        async fn an_error_in_a_200_removes_no_link() {
            let mut unread = link("public", Value::Null, false);
            unread["unread"] = true.into();
            let rival: fn(&mut Value) = |link| link["rival"] = true.into();
            for (held, strays, why, posts) in [
                (Some(unread), (|_| {}) as fn(&mut Value), "busy", 0),
                (None, rival, "exists", 1),
            ] {
                let (mut kdrive, calls) = kdrive(held, strays, false).await;
                let outcome = kdrive.create_share_link("/a.txt", restricted(None)).await;
                refused_for(outcome, why);
                assert_eq!(count(&calls, &format!("POST {LINK}")), posts, "{why}");
                assert_eq!(count(&calls, &format!("DELETE {LINK}")), 0, "{why}");
            }
        }

        #[tokio::test]
        async fn a_refusal_that_quotes_the_password_is_not_shown() {
            let (mut kdrive, _) = kdrive(None, |link| link["refused"] = true.into(), false).await;
            let refused = kdrive.create_share_link("/a.txt", restricted(None)).await;
            assert!(!format!("{refused:?}").contains(PASSWORD), "{refused:?}");
            refused_for(refused, "no plan for");
        }
    }

    fn test_provider() -> KDriveProvider {
        let config = KDriveConfig {
            api_token: secrecy::SecretString::from("test-token".to_string()),
            drive_id: "987654".to_string(),
            initial_path: None,
        };
        KDriveProvider::new(config)
    }

    /// A kDrive double whose root (id 1) holds `a.txt` (11) and, when
    /// `b_taken`, `b.txt` (12). A move answers that status and error code
    /// when `move_refusal` is `Some((status, error code))`, success
    /// otherwise.
    /// Returns a provider on it and the path of every move.
    async fn provider_on_kdrive_root(
        b_taken: bool,
        move_refusal: Option<(u16, &'static str)>,
    ) -> (
        KDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let moves: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&moves);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let file = |id: i64, name: &str| {
                        serde_json::json!({ "id": id, "name": name, "type": "file", "size": 3 })
                    };
                    if path.contains("/move/") {
                        seen.lock().unwrap().push(path);
                        return match move_refusal {
                            Some((status, code)) => (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                format!(
                                    r#"{{"result":"error","error":{{"code":"{code}","description":"refused, see conflict.txt"}}}}"#
                                ),
                            )
                                .into_response(),
                            None => axum::Json(serde_json::json!({ "result": "success", "data": {} }))
                                .into_response(),
                        };
                    }
                    let body = match path.as_str() {
                        "/3/drive/987654/files/1/files" => {
                            let mut data = vec![file(11, "a.txt")];
                            if b_taken {
                                data.push(file(12, "b.txt"));
                            }
                            serde_json::json!({ "result": "success", "data": data })
                        }
                        "/3/drive/987654/files/11" => {
                            serde_json::json!({ "result": "success", "data": file(11, "a.txt") })
                        }
                        "/3/drive/987654/files/12" => {
                            serde_json::json!({ "result": "success", "data": file(12, "b.txt") })
                        }
                        _ => serde_json::json!({ "result": "error" }),
                    };
                    axum::Json(body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, moves)
    }

    /// The bare `current` id reads the file as its bound row does: a 206
    /// fragment is refused and the destination stays as it was.
    #[tokio::test]
    async fn a_partial_answer_for_the_bare_current_row_is_not_saved() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::any(|uri: axum::http::Uri| async move {
                match uri.path() {
                    "/3/drive/987654/files/1/files" => axum::Json(serde_json::json!({
                        "result": "success",
                        "data": [{ "id": 11, "name": "a.txt", "type": "file", "size": 6 }]
                    }))
                    .into_response(),
                    "/2/drive/987654/files/11/download" => {
                        (axum::http::StatusCode::PARTIAL_CONTENT, "li").into_response()
                    }
                    _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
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

    /// Row 0 of the versions dialog, `current`, is the file itself: its
    /// download is the file's own (`/2/.../download`, never a versions URL),
    /// its restore sends no request at all, and a past version still
    /// downloads by its own id.
    #[tokio::test]
    async fn the_current_row_is_the_file_itself_and_a_past_one_its_version() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        // Every request is recorded whatever its method; only GETs are served.
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = Arc::clone(&log);
                async move {
                    let path = uri.path().to_string();
                    log.lock().unwrap().push(format!("{method} {path}"));
                    if method != axum::http::Method::GET {
                        return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                    }
                    let file =
                        serde_json::json!({ "id": 11, "name": "a.txt", "type": "file", "size": 4 });
                    match path.as_str() {
                        "/3/drive/987654/files/1/files" => {
                            axum::Json(serde_json::json!({ "result": "success", "data": [file] }))
                                .into_response()
                        }
                        "/2/drive/987654/files/11/download" => "live".into_response(),
                        "/3/drive/987654/files/11/versions/2/download" => "two".into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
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
            seen.lock()
                .unwrap()
                .iter()
                .all(|p| !p.contains("/versions")),
            "{seen:?}"
        );

        let before = seen.lock().unwrap().len();
        let restored = provider
            .restore_version("/a.txt", super::super::CURRENT_VERSION_ID)
            .await;
        assert!(
            matches!(restored, Err(ProviderError::NotSupported(_))),
            "{restored:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), before, "{seen:?}");

        provider
            .download_version("/a.txt", "11:2", out)
            .await
            .expect("a past version downloads by its id");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "two");
        // The listed current row is file 11 by its id.
        provider
            .download_version("/a.txt", "11:current", out)
            .await
            .expect("the listed current row downloads file 11");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "live");
        // Listed from file 12, or not bound at all: refused before any
        // request on a version, and the destination keeps its bytes.
        let before = seen.lock().unwrap().len();
        for id in ["12:2", "12:current", "2"] {
            let outcome = provider.download_version("/a.txt", id, out).await;
            assert!(outcome.is_err(), "{id}: {outcome:?}");
            let restored = provider.restore_version("/a.txt", id).await;
            assert!(restored.is_err(), "{id}: {restored:?}");
        }
        assert_eq!(std::fs::read_to_string(out).unwrap(), "live");
        assert!(
            seen.lock().unwrap()[before..]
                .iter()
                .all(|p| !p.contains("/versions/") && !p.contains("/download")),
            "{seen:?}"
        );
    }

    /// A kDrive double for the cache tests: `/docs` is folder 60 now,
    /// holding `a.txt` (11); folder 50 was cached as `/docs` and moved to
    /// `/archive/docs`, holding another `a.txt` (99). Each holds a folder
    /// `sub` (61 at the path, 51 in the moved one) with its own `a.txt` (12,
    /// 98). Every request is
    /// recorded as `METHOD target`.
    async fn kdrive_with_a_moved_folder() -> (
        KDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = Arc::clone(&log);
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let file = |id: i64| {
                        serde_json::json!({ "id": id, "name": "a.txt", "type": "file", "size": 3 })
                    };
                    let dir = |id: i64, path: &str| {
                        serde_json::json!({ "id": id, "name": "docs", "type": "dir", "path": path })
                    };
                    let sub = |id: i64, path: &str| {
                        serde_json::json!({ "id": id, "name": "sub", "type": "dir", "path": path })
                    };
                    let body = match (method.as_str(), target.as_str()) {
                        ("GET", "/3/drive/987654/files/1/files?with=path") => {
                            serde_json::json!({ "result": "success", "data": [dir(60, "/docs")] })
                        }
                        ("GET", "/3/drive/987654/files/60?with=path") => {
                            serde_json::json!({ "result": "success", "data": dir(60, "/docs") })
                        }
                        ("GET", "/3/drive/987654/files/50?with=path") => serde_json::json!({
                            "result": "success", "data": dir(50, "/archive/docs") }),
                        ("GET", "/3/drive/987654/files/60/files") => {
                            serde_json::json!({ "result": "success", "data": [file(11)] })
                        }
                        ("GET", "/3/drive/987654/files/50/files") => {
                            serde_json::json!({ "result": "success", "data": [file(99)] })
                        }
                        // `sub`: 61 in the folder at the path, 51 in the moved one.
                        ("GET", "/3/drive/987654/files/60/files?with=path") => serde_json::json!({
                            "result": "success", "data": [sub(61, "/docs/sub")] }),
                        ("GET", "/3/drive/987654/files/50/files?with=path")
                        | ("GET", "/3/drive/987654/files/70/files?with=path") => serde_json::json!({
                            "result": "success", "data": [sub(51, "/archive/docs/sub")] }),
                        // 70: confirmed at `/docs`, then moved before its
                        // children were listed.
                        ("GET", "/3/drive/987654/files/70?with=path") => {
                            serde_json::json!({ "result": "success", "data": dir(70, "/docs") })
                        }
                        ("GET", "/3/drive/987654/files/61/files?with=path")
                        | ("GET", "/3/drive/987654/files/51/files?with=path") => {
                            serde_json::json!({ "result": "success", "data": [] })
                        }
                        ("GET", "/3/drive/987654/files/61?with=path") => serde_json::json!({
                            "result": "success", "data": sub(61, "/docs/sub") }),
                        ("GET", "/3/drive/987654/files/51?with=path") => serde_json::json!({
                            "result": "success", "data": sub(51, "/archive/docs/sub") }),
                        ("GET", "/3/drive/987654/files/61/files") => {
                            serde_json::json!({ "result": "success", "data": [file(12)] })
                        }
                        ("GET", "/3/drive/987654/files/51/files") => {
                            serde_json::json!({ "result": "success", "data": [file(98)] })
                        }
                        ("DELETE", "/2/drive/987654/files/12") | ("DELETE", "/2/drive/987654/files/98") => {
                            serde_json::json!({ "result": "success", "data": true })
                        }
                        ("GET", "/2/drive/987654/files/11/download") => return "new".into_response(),
                        ("GET", "/2/drive/987654/files/99/download") => return "moved".into_response(),
                        ("DELETE", "/2/drive/987654/files/11") | ("DELETE", "/2/drive/987654/files/99") => {
                            serde_json::json!({ "result": "success", "data": true })
                        }
                        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                    };
                    axum::Json(body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, seen)
    }

    fn cache_docs_as(provider: &mut KDriveProvider, id: i64) {
        provider.dir_cache_insert(
            "/docs".to_string(),
            DirInfo {
                id,
                at: Some("/docs".into()),
            },
        );
    }

    /// `/docs` cached, then moved away by another client and
    /// made again under the same name. A download or a delete of
    /// `/docs/a.txt` acts on the file at that path now, never on the one in
    /// the moved folder.
    #[tokio::test]
    async fn a_folder_moved_after_caching_is_never_acted_in() {
        let (mut provider, seen) = kdrive_with_a_moved_folder().await;
        cache_docs_as(&mut provider, 50);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download("/docs/a.txt", local.to_str().unwrap(), None)
            .await
            .expect("the file at the path is read");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "new");
        cache_docs_as(&mut provider, 50);
        provider
            .delete("/docs/a.txt")
            .await
            .expect("the file at the path is deleted");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|l| l == "DELETE /2/drive/987654/files/11"),
            "{seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|l| l.contains("/files/50/") || l.contains("/files/99")),
            "the moved folder was acted in: {seen:?}"
        );
    }

    /// A lookup under a cached `/docs` that moved away confirms `/docs`
    /// before it looks in it: a lookup that fails below it caches nothing of
    /// the moved folder (its `sub` with the moved path), so a later delete of
    /// `/docs/sub/a.txt` deletes the file at the path, not the moved one.
    #[tokio::test]
    async fn a_failed_lookup_under_a_moved_folder_caches_nothing_of_it() {
        let (mut provider, seen) = kdrive_with_a_moved_folder().await;
        cache_docs_as(&mut provider, 50);
        let missing = provider.stat("/docs/sub/missing/x.txt").await;
        assert!(
            matches!(missing, Err(ProviderError::NotFound(_))),
            "{missing:?}"
        );
        provider
            .delete("/docs/sub/a.txt")
            .await
            .expect("the file at the path is deleted");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|l| l == "DELETE /2/drive/987654/files/12"),
            "{seen:?}"
        );
        assert!(
            !seen.iter().any(|l| l.contains("/files/50/")
                || l.contains("/files/51")
                || l.contains("/files/98")),
            "the moved folder was acted in: {seen:?}"
        );
    }

    /// `/docs` confirmed at its path, then moved before its children were
    /// listed: the listing places `sub` under the archive. Nothing is cached
    /// under `/docs/sub` and the moved child is never acted in; once the
    /// folder is no longer confirmed, the path is walked from the root.
    #[tokio::test]
    async fn a_folder_moved_between_its_confirmation_and_its_listing_is_not_acted_in() {
        let (mut provider, seen) = kdrive_with_a_moved_folder().await;
        cache_docs_as(&mut provider, 70);
        let raced = provider.delete("/docs/sub/a.txt").await;
        assert!(
            matches!(&raced, Err(ProviderError::ServerError(m)) if m.contains("moved while")),
            "{raced:?}"
        );
        assert!(!provider.dir_cache.contains_key("/docs/sub"));
        cache_docs_as(&mut provider, 50);
        provider
            .delete("/docs/sub/a.txt")
            .await
            .expect("the file at the path is deleted");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|l| l == "DELETE /2/drive/987654/files/12"),
            "{seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|l| l.contains("/files/51") || l.contains("/files/98")),
            "the moved folder was acted in: {seen:?}"
        );
    }

    /// A folder is cached under a path only when kDrive placed it there.
    #[test]
    fn a_folder_seen_at_another_path_is_not_cached() {
        let mut provider = test_provider();
        provider.cache_folder_seen("/docs/sub".into(), 51, Some("/archive/docs/sub".into()));
        provider.cache_folder_seen("/docs/x".into(), 52, None);
        assert!(!provider.dir_cache.contains_key("/docs/sub"));
        assert!(!provider.dir_cache.contains_key("/docs/x"));
        provider.cache_folder_seen("/docs/sub".into(), 61, Some("/docs/sub".into()));
        assert_eq!(provider.dir_cache.get("/docs/sub").map(|i| i.id), Some(61));
    }

    /// A cache that is still right costs one request, the folder's path,
    /// and no walk from the root.
    #[tokio::test]
    async fn a_cached_folder_still_in_place_costs_one_request() {
        let (mut provider, seen) = kdrive_with_a_moved_folder().await;
        cache_docs_as(&mut provider, 60);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download("/docs/a.txt", local.to_str().unwrap(), None)
            .await
            .expect("download");
        let seen = seen.lock().unwrap();
        assert_eq!(
            *seen,
            [
                "GET /3/drive/987654/files/60?with=path",
                "GET /3/drive/987654/files/60/files",
                "GET /2/drive/987654/files/11/download",
            ]
        );
    }

    /// D1: a folder id cached before another client moved the folder away
    /// (and made a new one under its name) is not trusted by a version
    /// action: the path is walked again from the root, so the file now at
    /// the path is the one listed, and the moved folder is never asked.
    #[tokio::test]
    async fn a_version_action_walks_again_past_a_folder_moved_after_caching() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = Arc::clone(&log);
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let file = |id: i64, size: i64| {
                        serde_json::json!({ "id": id, "name": "a.txt", "type": "file",
                            "size": size, "last_modified_at": 1_700_000_500 })
                    };
                    let body = match (method.as_str(), target.as_str()) {
                        ("GET", "/3/drive/987654/files/1/files?with=path") => serde_json::json!({
                            "result": "success",
                            "data": [{ "id": 60, "name": "docs", "type": "dir" }] }),
                        ("GET", "/3/drive/987654/files/60/files") => {
                            serde_json::json!({ "result": "success", "data": [file(11, 3)] })
                        }
                        ("GET", "/3/drive/987654/files/50/files") => {
                            serde_json::json!({ "result": "success", "data": [file(99, 5)] })
                        }
                        ("GET", "/3/drive/987654/files/11") => {
                            serde_json::json!({ "result": "success", "data": file(11, 3) })
                        }
                        ("GET", "/3/drive/987654/files/99") => {
                            serde_json::json!({ "result": "success", "data": file(99, 5) })
                        }
                        ("GET", "/3/drive/987654/files/11/versions")
                        | ("GET", "/3/drive/987654/files/99/versions") => serde_json::json!({
                            "result": "success", "data": [], "has_more": false, "cursor": null }),
                        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                    };
                    axum::Json(body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.dir_cache_insert(
            "/docs".to_string(),
            DirInfo {
                id: 50,
                at: Some("/docs".into()),
            },
        );

        let versions = provider
            .list_versions("/docs/a.txt")
            .await
            .expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(
            ids,
            [super::super::bound_current_row("11", "3/2023-11-14 22:21:40Z").as_str()],
            "the file at the path now is listed"
        );
        let seen = seen.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|l| l.contains("/files/50/") || l.contains("/files/99")),
            "the moved folder was asked: {seen:?}"
        );
    }

    /// The current row is bound to the size and last change its listing
    /// saw: a write before its download or during its body saves nothing
    /// and leaves the destination as it was; an unchanged file downloads.
    #[tokio::test]
    async fn a_kdrive_current_row_written_after_its_listing_saves_nothing() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let written = Arc::new(AtomicI64::new(0));
        let write_during_body = Arc::new(AtomicBool::new(false));
        let (log, at, during) = (
            Arc::clone(&seen),
            Arc::clone(&written),
            Arc::clone(&write_during_body),
        );
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (log, at, during) = (Arc::clone(&log), Arc::clone(&at), Arc::clone(&during));
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let file = serde_json::json!({ "id": 11, "name": "a.txt", "type": "file",
                        "size": 4, "last_modified_at": 1_700_000_500 + at.load(Ordering::SeqCst) });
                    let body = match (method.as_str(), target.as_str()) {
                        ("GET", "/3/drive/987654/files/1/files") => {
                            serde_json::json!({ "result": "success", "data": [file] })
                        }
                        ("GET", "/3/drive/987654/files/11") => {
                            serde_json::json!({ "result": "success", "data": file })
                        }
                        ("GET", "/3/drive/987654/files/11/versions") => serde_json::json!({
                            "result": "success", "data": [], "has_more": false, "cursor": null }),
                        ("GET", "/2/drive/987654/files/11/download") => {
                            if during.load(Ordering::SeqCst) {
                                at.fetch_add(1, Ordering::SeqCst);
                            }
                            return "live".into_response();
                        }
                        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                    };
                    axum::Json(body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.txt");
        let out = out.to_str().unwrap();

        let current = provider.list_versions("/a.txt").await.expect("versions")[0]
            .id
            .clone();
        provider
            .download_version("/a.txt", &current, out)
            .await
            .expect("an unchanged file downloads by its listed row");
        assert_eq!(std::fs::read_to_string(out).unwrap(), "live");

        std::fs::write(out, "mine").unwrap();
        written.store(1, Ordering::SeqCst);
        let before = seen.lock().unwrap().len();
        let outcome = provider.download_version("/a.txt", &current, out).await;
        assert!(
            matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(out).unwrap(), "mine");
        assert!(
            !seen.lock().unwrap()[before..]
                .iter()
                .any(|l| l.contains("/download")),
            "a file written since its listing was read: {seen:?}"
        );

        let current = provider.list_versions("/a.txt").await.expect("versions")[0]
            .id
            .clone();
        write_during_body.store(true, Ordering::SeqCst);
        let outcome = provider.download_version("/a.txt", &current, out).await;
        assert!(
            matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(out).unwrap(), "mine");
        let restored = provider.restore_version("/a.txt", &current).await;
        assert!(
            matches!(restored, Err(ProviderError::NotSupported(_))),
            "{restored:?}"
        );
    }

    /// The versions listing answers a page at a time: every page is read,
    /// so a version on the second page is listed and restored, not refused
    /// as missing.
    #[tokio::test]
    async fn a_kdrive_version_on_a_later_page_is_listed_and_restored() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let restored = Arc::new(AtomicBool::new(false));
        let (log, done) = (Arc::clone(&seen), Arc::clone(&restored));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let (log, done) = (Arc::clone(&log), Arc::clone(&done));
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let size = if done.load(Ordering::SeqCst) { 2 } else { 4 };
                    let file = serde_json::json!({ "id": 11, "name": "a.txt", "type": "file",
                        "size": size, "last_modified_at": if size == 2 { 1_700_000_900 } else { 1_700_000_500 } });
                    let version = |id: i64, size: i64, at: i64| {
                        serde_json::json!({ "id": id, "file_id": 11, "size": size, "created_at": at })
                    };
                    let body = match (method.as_str(), target.as_str()) {
                        ("GET", "/3/drive/987654/files/1/files") => {
                            serde_json::json!({ "result": "success", "data": [file] })
                        }
                        ("GET", "/3/drive/987654/files/11") => {
                            serde_json::json!({ "result": "success", "data": file })
                        }
                        ("GET", "/3/drive/987654/files/11/versions") => serde_json::json!({
                            "result": "success", "data": [version(3, 3, 1_700_000_300)],
                            "has_more": true, "cursor": "c2" }),
                        ("GET", "/3/drive/987654/files/11/versions?cursor=c2") => serde_json::json!({
                            "result": "success", "data": [version(2, 2, 1_700_000_200)],
                            "has_more": false, "cursor": null }),
                        ("POST", "/3/drive/987654/files/11/versions/2/restore") => {
                            done.store(true, Ordering::SeqCst);
                            serde_json::json!({ "result": "success", "data": true })
                        }
                        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                    };
                    axum::Json(body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));

        let versions = provider.list_versions("/a.txt").await.expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        let current = super::super::bound_current_row("11", "4/2023-11-14 22:21:40Z");
        assert_eq!(ids, [current.as_str(), "11:3", "11:2"]);
        // Restored, and not confirmed: kDrive names no version made and
        // lists no content hash.
        let outcome = provider.restore_version("/a.txt", "11:2").await;
        assert!(
            matches!(&outcome, Err(e) if crate::providers::was_applied(e) && e.to_string().contains("could not be confirmed")),
            "{outcome:?}"
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|l| l == "POST /3/drive/987654/files/11/versions/2/restore"),
            "{seen:?}"
        );
    }

    /// A restore answered 503 by a gateway may have been applied behind it:
    /// it is applied and unconfirmed, sent once, never a failure to retry.
    #[tokio::test]
    async fn a_kdrive_restore_a_gateway_answered_is_applied_and_not_confirmed() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let log = Arc::clone(&log);
                async move {
                    let target = uri.to_string();
                    log.lock().unwrap().push(format!("{method} {target}"));
                    let file = serde_json::json!({ "id": 11, "name": "a.txt", "type": "file",
                        "size": 4, "last_modified_at": 1_700_000_500 });
                    let body = match (method.as_str(), target.as_str()) {
                        ("GET", "/3/drive/987654/files/1/files") => {
                            serde_json::json!({ "result": "success", "data": [file] })
                        }
                        ("GET", "/3/drive/987654/files/11") => {
                            serde_json::json!({ "result": "success", "data": file })
                        }
                        ("GET", "/3/drive/987654/files/11/versions") => serde_json::json!({
                            "result": "success",
                            "data": [{ "id": 2, "file_id": 11, "size": 2, "created_at": 1_700_000_200 }],
                            "has_more": false, "cursor": null }),
                        ("POST", "/3/drive/987654/files/11/versions/2/restore") => {
                            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                        }
                        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                    };
                    axum::Json(body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        let outcome = provider.restore_version("/a.txt", "11:2").await;
        assert!(
            matches!(&outcome, Err(e) if crate::providers::was_applied(e) && e.to_string().contains("gateway")),
            "{outcome:?}"
        );
        let posts = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("POST "))
            .count();
        assert_eq!(posts, 1);
    }

    /// A second versions page with no `data`, or with no `has_more`, is
    /// not the end of the listing: the listing is refused, where before
    /// `{}` ended it with the first page's versions shown as all of them.
    #[tokio::test]
    async fn a_continuation_page_without_its_versions_or_its_end_is_refused() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        for second in [
            serde_json::json!({}),
            serde_json::json!({ "result": "success",
                "data": [{ "id": 2, "file_id": 11, "size": 2, "created_at": 1_700_000_200 }] }),
        ] {
            let seen: Arc<Mutex<Vec<String>>> = Arc::default();
            let log = Arc::clone(&seen);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let (log, second) = (Arc::clone(&log), second.clone());
                    async move {
                        let target = uri.to_string();
                        log.lock().unwrap().push(format!("{method} {target}"));
                        let file = serde_json::json!({ "id": 11, "name": "a.txt",
                            "type": "file", "size": 4, "last_modified_at": 1_700_000_500 });
                        let body = match (method.as_str(), target.as_str()) {
                            ("GET", "/3/drive/987654/files/1/files") => {
                                serde_json::json!({ "result": "success", "data": [file] })
                            }
                            ("GET", "/3/drive/987654/files/11") => {
                                serde_json::json!({ "result": "success", "data": file })
                            }
                            ("GET", "/3/drive/987654/files/11/versions") => serde_json::json!({
                                "result": "success",
                                "data": [{ "id": 3, "file_id": 11, "size": 3, "created_at": 1_700_000_300 }],
                                "has_more": true, "cursor": "c2" }),
                            ("GET", "/3/drive/987654/files/11/versions?cursor=c2") => second,
                            _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                        };
                        axum::Json(body).into_response()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = test_provider();
            provider.connected = true;
            provider.api_base_override = Some(format!("http://{addr}"));
            let listed = provider.list_versions("/a.txt").await;
            server.abort();
            assert!(
                matches!(listed, Err(ProviderError::ParseError(_))),
                "{listed:?}"
            );
            let seen = seen.lock().unwrap();
            assert!(
                seen.iter().any(|l| l.ends_with("versions?cursor=c2")),
                "{seen:?}"
            );
        }
    }

    /// A versions listing that still names a new page at the page limit is
    /// refused, not shown cut short, and does not page on for ever.
    #[tokio::test]
    async fn a_version_listing_past_the_page_limit_is_refused() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pages = std::sync::Arc::new(AtomicUsize::new(0));
        let read = std::sync::Arc::clone(&pages);
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            let read = std::sync::Arc::clone(&read);
            async move {
            let target = uri.to_string();
            if target.starts_with("/3/drive/987654/files/11/versions") {
                read.fetch_add(1, Ordering::SeqCst);
            }
            let file = serde_json::json!({ "id": 11, "name": "a.txt", "type": "file",
                "size": 4, "last_modified_at": 1_700_000_500 });
            let body = if target == "/3/drive/987654/files/1/files" {
                serde_json::json!({ "result": "success", "data": [file] })
            } else if target == "/3/drive/987654/files/11" {
                serde_json::json!({ "result": "success", "data": file })
            } else if target.starts_with("/3/drive/987654/files/11/versions") {
                let n: i64 = target
                    .split_once("cursor=c")
                    .and_then(|(_, n)| n.parse().ok())
                    .unwrap_or(0);
                serde_json::json!({ "result": "success",
                    "data": [{ "id": n + 1, "file_id": 11, "size": 3, "created_at": 1_700_000_000 + n }],
                    "has_more": true, "cursor": format!("c{}", n + 1) })
            } else {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            };
            axum::Json(body).into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        let listed = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            provider.list_versions("/a.txt"),
        )
        .await
        .expect("the listing ends");
        server.abort();
        assert!(
            matches!(&listed, Err(ProviderError::TransferFailed(m)) if m.contains("did not end within")),
            "{listed:?}"
        );
        // Exactly the cap: page 200 is read, the page it names is not.
        assert_eq!(
            pages.load(Ordering::SeqCst),
            super::super::VERSION_LISTING_MAX_PAGES
        );
    }

    /// kDrive's move names no conflict behaviour, so the destination is
    /// looked up first and a taken one refused before any move.
    #[tokio::test]
    async fn rename_refuses_a_taken_destination_before_moving() {
        let (mut provider, moves) = provider_on_kdrive_root(true, None).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_moves = moves.lock().unwrap().clone();
            assert!(seen_moves.is_empty(), "{:?}", seen_moves);
        }
    }

    /// A name taken between the look and the move is refused by kDrive with
    /// 409; that is AlreadyExists, not a server error.
    #[tokio::test]
    async fn a_move_kdrive_refuses_for_a_taken_name_is_already_exists() {
        let (mut provider, moves) =
            provider_on_kdrive_root(false, Some((409, "conflict_error"))).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert_eq!(moves.lock().unwrap().len(), 1);
    }

    /// A refused move whose error code is not `conflict_error` is not a
    /// taken name, whatever its status or its text says (here a 409 about a
    /// missing folder, whose description mentions `conflict.txt`).
    #[tokio::test]
    async fn only_a_conflict_error_code_is_a_taken_name() {
        let (mut provider, _) =
            provider_on_kdrive_root(false, Some((409, "destination_not_found"))).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            outcome.is_err() && !matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
    }

    /// A kDrive double whose root (id 1) holds the files `files` (id, name)
    /// and keeps them: a move renames (409 `conflict_error` onto a name taken
    /// by another file) and a delete removes; a share link or a version
    /// restore is only recorded. Returns a provider on it, the files, and
    /// every change as `move ID NAME`, `delete ID`, or the method and the
    /// path after `files/` of a link or restore (`POST 10/link`).
    #[allow(clippy::type_complexity)]
    async fn provider_on_kdrive_files(
        files: &[(i64, &str)],
    ) -> (
        KDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<(i64, String)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let store: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(
            files
                .iter()
                .map(|(id, name)| (*id, name.to_string()))
                .collect(),
        ));
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let (items, seen) = (Arc::clone(&store), Arc::clone(&changes));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let (items, seen) = (Arc::clone(&items), Arc::clone(&seen));
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16).await.unwrap();
                    let args: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let mut items = items.lock().unwrap();
                    let file = |id: i64, name: &str| {
                        serde_json::json!({ "id": id, "name": name, "type": "file", "size": 3 })
                    };
                    let ok = |data: serde_json::Value| {
                        axum::Json(serde_json::json!({ "result": "success", "data": data }))
                            .into_response()
                    };
                    let id_in = |p: &str, prefix: &str| -> i64 {
                        p.trim_start_matches(prefix)
                            .split('/')
                            .next()
                            .unwrap()
                            .parse()
                            .unwrap()
                    };
                    if path == "/3/drive/987654/files/1/files" {
                        return ok(serde_json::json!(items
                            .iter()
                            .map(|(id, name)| file(*id, name))
                            .collect::<Vec<_>>()));
                    }
                    if path.ends_with("/link") || path.ends_with("/restore") {
                        let id = path
                            .trim_start_matches("/2/drive/987654/files/")
                            .trim_start_matches("/3/drive/987654/files/");
                        seen.lock().unwrap().push(format!("{method} {id}"));
                        return ok(serde_json::json!({ "url": "https://kdrive.test/link" }));
                    }
                    if path.contains("/move/") {
                        let id = id_in(&path, "/3/drive/987654/files/");
                        let name = args["name"].as_str().unwrap_or("").to_string();
                        if items.iter().any(|(other, n)| *other != id && *n == name) {
                            return (
                                axum::http::StatusCode::CONFLICT,
                                r#"{"result":"error","error":{"code":"conflict_error"}}"#,
                            )
                                .into_response();
                        }
                        seen.lock().unwrap().push(format!("move {id} {name}"));
                        if let Some(item) = items.iter_mut().find(|(other, _)| *other == id) {
                            item.1 = name;
                        }
                        return ok(serde_json::json!({}));
                    }
                    if method == axum::http::Method::DELETE {
                        let id = id_in(&path, "/2/drive/987654/files/");
                        seen.lock().unwrap().push(format!("delete {id}"));
                        items.retain(|(other, _)| *other != id);
                        return ok(serde_json::json!({}));
                    }
                    let id = id_in(&path, "/3/drive/987654/files/");
                    match items.iter().find(|(other, _)| *other == id) {
                        Some((id, name)) => ok(file(*id, name)),
                        None => (
                            axum::http::StatusCode::NOT_FOUND,
                            r#"{"result":"error","error":{"code":"object_not_found"}}"#,
                        )
                            .into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, store, changes)
    }

    /// A rename or a delete forgot only the folder id cached for its own
    /// path, while a listing caches every subfolder: after `/dst` was
    /// replaced (its old folder set aside and trashed) `/dst/sub` still
    /// resolved to the trashed folder, and a `put` there wrote into it. The
    /// ids under both paths are forgotten.
    #[tokio::test]
    async fn a_rename_or_delete_forgets_the_folder_ids_cached_under_it() {
        let (mut provider, _, _) =
            provider_on_kdrive_files(&[(21, "dst"), (22, "gone"), (23, "dstx")]).await;
        for (path, id) in [
            ("/dst", 21),
            ("/dst/sub", 31),
            ("/moved/old", 32),
            ("/gone/deep/er", 33),
            ("/dstx", 23),
        ] {
            provider.dir_cache_insert(path.to_string(), DirInfo { id, at: None });
        }
        provider.rename("/dst", "/moved").await.expect("rename");
        provider.delete("/gone").await.expect("delete");
        let mut cached: Vec<&str> = provider.dir_cache.keys().map(String::as_str).collect();
        cached.sort();
        assert_eq!(cached, ["/dstx"], "a sibling sharing the prefix stays");
    }

    /// A replace forwarded to the rename, which refuses the file it is meant
    /// to replace: the served WebDAV MOVE with `Overwrite: T` failed with
    /// AlreadyExists. The file at the destination is set aside, the source
    /// renamed in, and the one set aside deleted.
    #[tokio::test]
    async fn a_replace_sets_the_old_file_aside_and_deletes_it() {
        let (mut provider, store, changes) =
            provider_on_kdrive_files(&[(11, "a.txt"), (12, "b.txt")]).await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        assert_eq!(*store.lock().unwrap(), [(11, "b.txt".to_string())]);
        let changes = changes.lock().unwrap().clone();
        assert_eq!(changes.len(), 3, "{changes:?}");
        assert!(
            changes[0].starts_with("move 12 .aeroftp-replaced-") && changes[0].ends_with(".b.txt"),
            "{changes:?}"
        );
        assert_eq!(changes[1..], ["move 11 b.txt", "delete 12"]);
    }

    /// A folder lookup falls back to another letter case and caches the
    /// spelling it was given, so `/Dst` can hold the id of `dst`. A rename
    /// or delete forgot only its own spelling: `/Dst/sub` kept the id of the
    /// moved folder and `/GONE/deep` that of the trashed one. Every
    /// capitalization goes; a sibling sharing the prefix stays.
    #[tokio::test]
    async fn a_rename_or_delete_forgets_the_folder_ids_cached_under_any_case() {
        let (mut provider, _, _) =
            provider_on_kdrive_files(&[(21, "dst"), (22, "gone"), (23, "dstx")]).await;
        for (path, id) in [
            ("/Dst", 21),
            ("/Dst/sub", 31),
            ("/GONE/deep", 33),
            ("/Dstx", 23),
        ] {
            provider.dir_cache_insert(path.to_string(), DirInfo { id, at: None });
        }
        provider.rename("/dst", "/moved").await.expect("rename");
        provider.delete("/gone").await.expect("delete");
        let mut cached: Vec<&str> = provider.dir_cache.keys().map(String::as_str).collect();
        cached.sort();
        assert_eq!(cached, ["/Dstx"], "a sibling sharing the prefix stays");
    }

    /// A kDrive double whose root (id 1) holds the folders `folders` (id,
    /// name) and whose trash holds `trashed` (id, name, the id of the folder
    /// it was trashed from). Returns a provider on it and every purge as
    /// `purge ID`.
    async fn provider_on_kdrive_trash(
        folders: &'static [(i64, &'static str)],
        trashed: &'static [(i64, &'static str, i64)],
    ) -> (
        KDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_on_kdrive_trash_paged(folders, trashed, usize::MAX).await
    }

    /// The trash double's answer with `per_page` set to it: the envelope
    /// without its `has_more`.
    const NO_HAS_MORE: usize = usize::MAX - 1;
    /// The trash double's answer with `per_page` set to it: `has_more` under
    /// the cursor the request carried.
    const SAME_CURSOR: usize = usize::MAX - 2;

    /// [`provider_on_kdrive_trash`] listing the trash `per_page` items at a
    /// time in the documented envelope (`data`, `has_more`, `cursor` at the
    /// top level). With `per_page` 0 the first item comes with `has_more`
    /// and no cursor; see [`NO_HAS_MORE`] and [`SAME_CURSOR`].
    async fn provider_on_kdrive_trash_paged(
        folders: &'static [(i64, &'static str)],
        trashed: &'static [(i64, &'static str, i64)],
        per_page: usize,
    ) -> (
        KDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let purges: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&purges);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let cursor: usize = req
                        .uri()
                        .query()
                        .and_then(|q| q.strip_prefix("cursor="))
                        .and_then(|c| c.parse().ok())
                        .unwrap_or(0);
                    let ok = |data: serde_json::Value| {
                        axum::Json(serde_json::json!({ "result": "success", "data": data }))
                            .into_response()
                    };
                    if req.method() == axum::http::Method::DELETE {
                        let id = path.rsplit('/').next().unwrap_or("").to_string();
                        seen.lock().unwrap().push(format!("purge {id}"));
                        return ok(serde_json::json!({}));
                    }
                    match path.as_str() {
                        "/3/drive/987654/files/1/files" => ok(serde_json::json!(folders
                            .iter()
                            .map(|(id, name)| serde_json::json!({ "id": id, "name": name, "type": "dir" }))
                            .collect::<Vec<_>>())),
                        "/3/drive/987654/trash" => {
                            let items: Vec<serde_json::Value> = trashed
                                .iter()
                                .map(|(id, name, parent)| serde_json::json!({
                                    "id": id, "name": name, "type": "file", "parent_id": parent,
                                }))
                                .collect();
                            // The documented v3 envelope: `cursor` and
                            // `has_more` beside `data` at the top level.
                            let page = |data: &[serde_json::Value], has_more: bool, cursor: Option<String>| {
                                axum::Json(serde_json::json!({
                                    "result": "success",
                                    "data": data,
                                    "has_more": has_more,
                                    "cursor": cursor,
                                    "response_at": 1,
                                }))
                                .into_response()
                            };
                            if per_page == NO_HAS_MORE {
                                // The envelope without its `has_more`.
                                return axum::Json(serde_json::json!({
                                    "result": "success",
                                    "data": &items[..1],
                                    "response_at": 1,
                                }))
                                .into_response();
                            }
                            if per_page == SAME_CURSOR {
                                // More announced under the cursor just read.
                                return page(&items[..1], true, Some("0".to_string()));
                            }
                            if per_page >= items.len() {
                                return page(&items, false, None);
                            }
                            if per_page == 0 {
                                // More announced, no cursor to reach it.
                                return page(&items[..1], true, None);
                            }
                            let to = items.len().min(cursor.saturating_add(per_page));
                            page(
                                &items[cursor.min(items.len())..to],
                                to < items.len(),
                                (to < items.len()).then(|| to.to_string()),
                            )
                        }
                        _ => ok(serde_json::json!([])),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.root_file_id = 1;
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, purges)
    }

    /// The purge after a delete looked the trash up by name alone: with
    /// `/old/a.txt` and `/new/a.txt` both trashed, `delete_permanent` of
    /// `/new/a.txt` purged `/old/a.txt`, listed first. It takes the item
    /// trashed from the path's folder, found by exact names; with no such
    /// folder nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_takes_the_trashed_item_of_its_own_folder() {
        let (mut provider, purges) = provider_on_kdrive_trash(
            &[(21, "old"), (22, "new")],
            &[(31, "a.txt", 21), (32, "a.txt", 22)],
        )
        .await;
        assert!(provider
            .delete_permanent("/new/a.txt")
            .await
            .expect("purge"));
        assert_eq!(*purges.lock().unwrap(), ["purge 32"]);
        assert!(!provider
            .delete_permanent("/NEW/a.txt")
            .await
            .expect("no folder of that case"));
        assert_eq!(purges.lock().unwrap().len(), 1);
    }

    /// Two generations of `a.txt` trashed from `/new`: the purge took the
    /// first one listed, which the trash cannot tell to be this path. It is
    /// refused, as Proton refuses it, and nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_two_trashed_items_of_one_name() {
        let (mut provider, purges) =
            provider_on_kdrive_trash(&[(22, "new")], &[(31, "a.txt", 22), (32, "a.txt", 22)]).await;
        let outcome = provider.delete_permanent("/new/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("2 items")),
            "{outcome:?}"
        );
        {
            let seen_purges = purges.lock().unwrap().clone();
            assert!(seen_purges.is_empty(), "{:?}", seen_purges);
        }
    }

    /// The trash listing read its first page only: with the two generations
    /// of `a.txt` on two pages, the first looked like the only one and was
    /// purged. Every page is read before the purge is decided.
    #[tokio::test]
    async fn a_permanent_delete_reads_every_trash_page_before_it_decides() {
        let (mut provider, purges) = provider_on_kdrive_trash_paged(
            &[(22, "new")],
            &[(31, "a.txt", 22), (32, "a.txt", 22)],
            1,
        )
        .await;
        let outcome = provider.delete_permanent("/new/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("2 items")),
            "{outcome:?}"
        );
        {
            let seen_purges = purges.lock().unwrap().clone();
            assert!(seen_purges.is_empty(), "{:?}", seen_purges);
        }
    }

    /// A listing that announces more items without a cursor to reach them
    /// read as complete, and the one item read was purged. It is an error,
    /// and nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_a_trash_announced_beyond_its_cursor() {
        let (mut provider, purges) = provider_on_kdrive_trash_paged(
            &[(22, "new")],
            &[(31, "a.txt", 22), (32, "a.txt", 22)],
            0,
        )
        .await;
        let outcome = provider.delete_permanent("/new/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("cursor")),
            "{outcome:?}"
        );
        {
            let seen_purges = purges.lock().unwrap().clone();
            assert!(seen_purges.is_empty(), "{:?}", seen_purges);
        }
    }

    /// A page without `has_more`, which the API documents as always
    /// present, read as the end of the trash and the one item read was
    /// purged. It is an error, and nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_a_trash_page_that_does_not_say_if_more_follows() {
        let (mut provider, purges) = provider_on_kdrive_trash_paged(
            &[(22, "new")],
            &[(31, "a.txt", 22), (32, "a.txt", 22)],
            NO_HAS_MORE,
        )
        .await;
        let outcome = provider.delete_permanent("/new/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("more items follow")),
            "{outcome:?}"
        );
        assert!(purges.lock().unwrap().is_empty());
    }

    /// A page announcing more items under the cursor just read was asked
    /// again and again until the page limit. It is refused at once.
    #[tokio::test]
    async fn a_permanent_delete_refuses_a_trash_cursor_that_does_not_move() {
        let (mut provider, purges) = provider_on_kdrive_trash_paged(
            &[(22, "new")],
            &[(31, "a.txt", 22), (32, "a.txt", 22)],
            SAME_CURSOR,
        )
        .await;
        let outcome = provider.delete_permanent("/new/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("cursor just read")),
            "{outcome:?}"
        );
        assert!(purges.lock().unwrap().is_empty());
    }

    /// One item of [`provider_on_kdrive_tree`]: id, name, parent id, `dir`
    /// or `file`.
    type KDriveDoubleItem = (i64, String, i64, String);

    /// A kDrive double holding the tree `items` (the root is 1): folder
    /// listings and a delete. Returns a provider on it, the items (which a
    /// test may change as another client would) and every delete as
    /// `delete ID`.
    #[allow(clippy::type_complexity)]
    async fn provider_on_kdrive_tree(
        items: &[(i64, &str, i64, &str)],
    ) -> (
        KDriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<KDriveDoubleItem>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let store: Arc<Mutex<Vec<KDriveDoubleItem>>> = Arc::new(Mutex::new(
            items
                .iter()
                .map(|(id, name, parent, kind)| (*id, name.to_string(), *parent, kind.to_string()))
                .collect(),
        ));
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let (held, seen) = (Arc::clone(&store), Arc::clone(&changes));
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (held, seen) = (Arc::clone(&held), Arc::clone(&seen));
                async move {
                    let path = req.uri().path().to_string();
                    let mut items = held.lock().unwrap();
                    let ok = |data: serde_json::Value| {
                        axum::Json(serde_json::json!({ "result": "success", "data": data }))
                            .into_response()
                    };
                    if req.method() == axum::http::Method::DELETE {
                        let id: i64 = path.rsplit('/').next().unwrap().parse().unwrap();
                        seen.lock().unwrap().push(format!("delete {id}"));
                        items.retain(|i| i.0 != id);
                        return ok(serde_json::json!({}));
                    }
                    let Some(folder) = path
                        .strip_prefix("/3/drive/987654/files/")
                        .and_then(|rest| rest.strip_suffix("/files"))
                        .and_then(|id| id.parse::<i64>().ok())
                    else {
                        return ok(serde_json::json!({}));
                    };
                    ok(serde_json::json!(items
                        .iter()
                        .filter(|i| i.2 == folder)
                        .map(|i| serde_json::json!({ "id": i.0, "name": i.1, "type": i.3 }))
                        .collect::<Vec<_>>()))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.root_file_id = 1;
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, store, changes)
    }

    /// CodeRabbit on #979: the emptiness check lists the folder, and kDrive's
    /// `list` moves the session into it; after the folder was deleted the
    /// session stayed inside it, so a later relative path resolved from a
    /// folder that no longer exists. The session stays where it was.
    #[tokio::test]
    async fn rmdir_leaves_the_session_where_it_was() {
        let (mut provider, _, changes) = provider_on_kdrive_tree(&[(21, "docs", 1, "dir")]).await;
        provider.current_path = "/".to_string();
        provider.current_file_id = 1;
        provider.rmdir("/docs").await.expect("an empty folder goes");
        assert_eq!(*changes.lock().unwrap(), ["delete 21"]);
        assert_eq!(
            (provider.current_path.as_str(), provider.current_file_id),
            ("/", 1)
        );
    }

    /// CodeRabbit on #1350: `stat("/")` lists the root to prove it is
    /// reachable, and that listing moved the session to the root, so after
    /// `cd /docs` a root probe made later relative paths resolve from `/`.
    #[tokio::test]
    async fn a_root_stat_leaves_the_session_where_it_was() {
        let (mut provider, _, _) = provider_on_kdrive_tree(&[(21, "docs", 1, "dir")]).await;
        provider.current_path = "/docs".to_string();
        provider.current_file_id = 21;
        assert!(provider.stat("/").await.expect("the root answers").is_dir);
        assert!(provider.exists("/").await.expect("the root answers"));
        assert_eq!(
            (provider.current_path.as_str(), provider.current_file_id),
            ("/docs", 21)
        );
    }

    /// `cd /docs` beside only `Docs` resolved to `Docs` through the case
    /// fallback and cached it as `/docs` (a listing there cached its
    /// subfolders too). After another client made a real `docs`, `rm
    /// /docs/x.txt` took the parent from the cache and deleted `Docs/x.txt`.
    /// A fallback caches nothing now.
    #[tokio::test]
    async fn a_delete_after_a_fallback_cd_takes_the_folder_named() {
        let (mut provider, items, changes) = provider_on_kdrive_tree(&[
            (21, "Docs", 1, "dir"),
            (23, "sub", 21, "dir"),
            (31, "x.txt", 21, "file"),
        ])
        .await;
        provider.cd("/docs").await.expect("cd through the fallback");
        provider
            .list("/docs")
            .await
            .expect("ls through the fallback");
        let spelled: Vec<&String> = provider
            .dir_cache
            .keys()
            .filter(|k| k.starts_with("/docs"))
            .collect();
        assert!(
            spelled.is_empty(),
            "cached through the fallback: {spelled:?}"
        );
        items.lock().unwrap().extend([
            (22, "docs".to_string(), 1, "dir".to_string()),
            (32, "x.txt".to_string(), 22, "file".to_string()),
        ]);
        provider.delete("/docs/x.txt").await.expect("rm");
        assert_eq!(*changes.lock().unwrap(), ["delete 32"]);
    }

    /// With only `Docs` there, `rm /docs/x.txt` resolved `/docs` to `Docs`
    /// through the fallback and deleted `Docs/x.txt`. A step that deletes
    /// resolves every folder on the path exactly.
    #[tokio::test]
    async fn a_delete_under_a_folder_of_another_case_is_refused() {
        let (mut provider, _, changes) =
            provider_on_kdrive_tree(&[(21, "Docs", 1, "dir"), (31, "x.txt", 21, "file")]).await;
        let outcome = provider.delete("/docs/x.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(changes.lock().unwrap().is_empty());
    }

    /// With only `Docs` there, `put x.txt /docs/x.txt` resolved `/docs` to
    /// `Docs` through the fallback and uploaded into it, where `conflict=version`
    /// adds a version to a file the caller never named. The parent of an
    /// upload resolves exactly.
    #[tokio::test]
    async fn an_upload_into_a_folder_of_another_case_is_refused() {
        let (mut provider, _, changes) =
            provider_on_kdrive_tree(&[(21, "Docs", 1, "dir"), (31, "x.txt", 21, "file")]).await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("x.txt");
        std::fs::write(&local, b"new content").unwrap();
        let outcome = provider
            .upload(&local.to_string_lossy(), "/docs/x.txt", None)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(changes.lock().unwrap().is_empty());
    }

    /// kDrive keeps `A.txt` and `a.txt` as two files, and the lookup falls
    /// back to another case: `rm /a.txt` beside only `A.txt` trashed
    /// `A.txt`. A delete takes the exact name only.
    #[tokio::test]
    async fn a_delete_does_not_take_a_file_of_another_case() {
        let (mut provider, store, changes) = provider_on_kdrive_files(&[(10, "A.txt")]).await;
        let outcome = provider.delete("/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(changes.lock().unwrap().is_empty());
        assert_eq!(*store.lock().unwrap(), [(10, "A.txt".to_string())]);
    }

    /// Asked for `a.txt` beside only `A.txt`, the share link calls and the
    /// version restore found `A.txt` ignoring the case: a link on `A.txt`
    /// was created or removed (its URL cannot be made again) and `A.txt`
    /// was rolled back. They take the exact name only.
    #[tokio::test]
    async fn links_and_restores_do_not_take_a_file_of_another_case() {
        let (mut provider, _, changes) = provider_on_kdrive_files(&[(10, "A.txt")]).await;
        let created = provider
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await;
        assert!(
            matches!(created, Err(ProviderError::NotFound(_))),
            "{created:?}"
        );
        let removed = provider.remove_share_link("/a.txt").await;
        assert!(
            matches!(removed, Err(ProviderError::NotFound(_))),
            "{removed:?}"
        );
        let restored = provider.restore_version("/a.txt", "10:7").await;
        assert!(
            matches!(restored, Err(ProviderError::NotFound(_))),
            "{restored:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// A replace onto `a.txt` beside only `A.txt` took `A.txt` for the file
    /// to replace: it was set aside and deleted. Only an item of the exact
    /// name is replaced; here the replace is the rename, whose look before
    /// the move refuses the name taken in another case, and nothing changes.
    #[tokio::test]
    async fn a_replace_does_not_delete_a_file_of_another_case() {
        let (mut provider, store, changes) =
            provider_on_kdrive_files(&[(10, "A.txt"), (11, "x.txt")]).await;
        let outcome = provider.replace("/x.txt", "/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
        assert_eq!(store.lock().unwrap().len(), 2);
    }

    /// Upload a 300 KB file to the v3 upload route of a local fixture that
    /// answers `status` and `body`; returns the outcome and the updates.
    async fn upload_against_fixture(
        status: u16,
        body: &str,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![Route::post("/3/drive/987654/upload", status, body)]).await;
        let mut provider = test_provider();
        provider.api_base_override = Some(base);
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

    /// The v3 upload streams the file: the bar follows the bytes going out and
    /// reaches 100 only after kDrive's answer has been parsed (KD-005). It used
    /// to report 0, then the total after the response.
    #[tokio::test]
    async fn upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) = upload_against_fixture(
            200,
            r#"{"result":"success","data":{"id":42,"name":"f.bin"}}"#,
        )
        .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) =
            upload_against_fixture(500, r#"{"result":"error","error":{"code":"x"}}"#).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);

        // A success status whose body is not the upload answer is a failure.
        let (outcome, updates) = upload_against_fixture(200, "<html>").await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    #[test]
    fn api_url_v2_and_v3_embed_drive_id() {
        let p = test_provider();
        assert_eq!(
            p.api_url_v2("/files"),
            format!("{}/2/drive/987654/files", API_BASE)
        );
        assert_eq!(
            p.api_url_v3("/files"),
            format!("{}/3/drive/987654/files", API_BASE)
        );
        assert_eq!(p.api_url_v2(""), format!("{}/2/drive/987654", API_BASE));
    }

    #[test]
    fn classify_kdrive_connect_auth_maps_401_and_404_only() {
        // 401 = invalid API token.
        match KDriveProvider::classify_kdrive_connect_auth(401, "987654") {
            Some(ProviderError::AuthenticationFailed(msg)) => {
                assert!(msg.contains("Invalid API token"), "got: {msg}");
            }
            other => panic!("401 must map to AuthenticationFailed, got {other:?}"),
        }
        // 404 = unknown drive_id, and the id is embedded in the hint.
        match KDriveProvider::classify_kdrive_connect_auth(404, "987654") {
            Some(ProviderError::AuthenticationFailed(msg)) => {
                assert!(
                    msg.contains("987654"),
                    "drive_id must be embedded, got: {msg}"
                );
                assert!(msg.contains("not found"), "got: {msg}");
            }
            other => panic!("404 must map to AuthenticationFailed, got {other:?}"),
        }
        // Every other status defers to the caller (None).
        for status in [200u16, 204, 400, 403, 409, 429, 500, 502, 503] {
            assert!(
                KDriveProvider::classify_kdrive_connect_auth(status, "987654").is_none(),
                "status {status} must defer to the caller"
            );
        }
    }

    #[test]
    fn normalize_path_preserves_root_and_trims_trailing() {
        assert_eq!(KDriveProvider::normalize_path(""), "/");
        assert_eq!(KDriveProvider::normalize_path("/"), "/");
        assert_eq!(KDriveProvider::normalize_path("foo"), "/foo");
        assert_eq!(KDriveProvider::normalize_path("/foo/"), "/foo");
        assert_eq!(KDriveProvider::normalize_path(r"a\b"), "/a/b");
    }

    #[test]
    fn split_path_handles_root_nested_and_bare() {
        assert_eq!(KDriveProvider::split_path("/file.txt"), ("/", "file.txt"));
        assert_eq!(KDriveProvider::split_path("/a/b/c"), ("/a/b", "c"));
        assert_eq!(KDriveProvider::split_path("bare"), ("/", "bare"));
        assert_eq!(KDriveProvider::split_path("/a/"), ("/", "a"));
    }

    #[test]
    fn resolve_path_joins_relative_against_current_path() {
        let mut p = test_provider();
        p.current_path = "/docs".to_string();
        assert_eq!(p.resolve_path("/abs"), "/abs");
        assert_eq!(p.resolve_path("."), "/docs");
        assert_eq!(p.resolve_path(""), "/docs");
        assert_eq!(p.resolve_path("child"), "/docs/child");
        assert_eq!(p.resolve_path("sub/leaf"), "/docs/sub/leaf");

        // when current_path is root, no double slash
        let mut p2 = test_provider();
        p2.current_path = "/".to_string();
        assert_eq!(p2.resolve_path("child"), "/child");
    }

    /// kDrive answers past versions oldest first; the versions dialog reads
    /// row 0 as the current one, then newest first.
    #[test]
    fn kdrive_versions_come_back_after_the_file_newest_first() {
        let listed: Vec<super::KDriveVersion> = serde_json::from_str(
            r#"[{"id":1,"size":7,"created_at":1794841200,"version_number":1},
                {"id":2,"size":11,"created_at":1794841300,"version_number":2},
                {"id":3,"size":16,"created_at":1794841400,"version_number":3}]"#,
        )
        .expect("parse");
        let mut file = super::RemoteEntry::directory("v.txt".into(), "/v.txt".into());
        file.is_dir = false;
        file.size = 20;
        let versions = super::versions_in_dialog_order(listed, &file, 7, false);
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["7:current", "7:3", "7:2", "7:1"]);
        assert_eq!(versions[0].size, 20);
    }

    /// Two versions of one second, listed oldest first: the later one in
    /// the version sequence comes first.
    #[test]
    fn kdrive_versions_of_one_second_come_newest_first_by_their_number() {
        let listed: Vec<super::KDriveVersion> = serde_json::from_str(
            r#"[{"id":5,"size":7,"created_at":1794841200,"version_number":1},
                {"id":6,"size":11,"created_at":1794841300,"version_number":2},
                {"id":7,"size":16,"created_at":1794841300,"version_number":3}]"#,
        )
        .expect("parse");
        let mut file = super::RemoteEntry::directory("v.txt".into(), "/v.txt".into());
        file.is_dir = false;
        let versions = super::versions_in_dialog_order(listed, &file, 9, false);
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["9:current", "9:7", "9:6", "9:5"]);
    }

    /// A row of file 12 in the answer for file 11 would be bound `11:2`, and
    /// its number would then fetch or restore revision 2 of file 11: it is
    /// not listed. A row that names no file stays.
    #[test]
    fn a_kdrive_version_row_of_another_file_is_not_listed() {
        let listed: Vec<super::KDriveVersion> = serde_json::from_str(
            r#"[{"id":2,"file_id":12,"size":7,"created_at":1794841200},
                {"id":3,"file_id":11,"size":9,"created_at":1794841300},
                {"id":4,"size":5,"created_at":1794841400}]"#,
        )
        .expect("parse");
        let mut file = super::RemoteEntry::directory("v.txt".into(), "/v.txt".into());
        file.is_dir = false;
        let versions = super::versions_in_dialog_order(listed, &file, 11, false);
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["11:current", "11:4", "11:3"]);
    }

    // ─── Chunked upload session ──────────────────────────────────────────

    /// How the upload-session double answers.
    #[derive(Clone, Copy, Default)]
    struct SessionDouble {
        /// Report a chunk hash other than that of the bytes received.
        alter_chunk: bool,
        /// Report a stored file hash other than the one the chunks make.
        alter_file: bool,
        /// Name an upload host outside Infomaniak for the chunks.
        foreign_host: bool,
        /// Refuse the start as kDrive refuses a write in its root.
        refuse_start: bool,
        /// Answer the finish with this status instead of closing the session.
        finish_status: Option<u16>,
        /// Answer the first finish 429, as kDrive's rate limit does, with this
        /// `Retry-After`.
        finish_429_once: Option<&'static str>,
        /// Refuse every cancel with a 400 that is not the gone-session one.
        refuse_cancel: bool,
        /// Acknowledge a chunk with `data: {}`, no hash.
        omit_chunk_hash: bool,
        /// Answer the chunk with a redirect to a second listener.
        redirect_chunk: bool,
        /// Close the session with an empty file hash.
        empty_finish_hash: bool,
        /// The hash endpoint returns a digest the chunks did not make.
        lookup_mismatch: bool,
        /// The trash DELETE of the stored file is refused.
        refuse_trash: bool,
        /// A refused finish's description repeats a synthetic session token.
        echo_token: bool,
        /// Finish answers 200 with a file object and no `result`.
        omit_finish_result: bool,
        /// The cancel answers 200 with `result: error`.
        cancel_http_ok_but_error: bool,
        /// The cancel answers 200 with a page that is not JSON.
        cancel_http_ok_but_garbage: bool,
        /// The first cancel is accepted and then held, so a drop can land
        /// while that request is still unanswered.
        stall_first_cancel: bool,
        /// Finish returns a nested digest that is not 16 hex digits.
        short_finish_digest: bool,
        /// Finish returns 200 with a body larger than an acknowledgement.
        oversized_finish: bool,
        /// The trash DELETE returns 200 with `result: error`.
        trash_result_error: bool,
        /// The cancel DELETE returns 200 with empty JSON `{}`.
        cancel_empty_json: bool,
        /// The trash DELETE returns 502 (unknown outcome).
        trash_502: bool,
        /// The trash DELETE returns 200 with empty JSON `{}` (unconfirmed outcome).
        trash_empty_json: bool,
        /// Hold POST /upload/session/start until the test releases it.
        stall_start: bool,
        /// Hold POST /upload/session/tok/finish until the test releases it.
        stall_finish: bool,
    }

    /// What the double saw: every request as `METHOD path`, the start's JSON,
    /// and each chunk's query, length and XXH3.
    struct SessionLog {
        requests: Vec<String>,
        start: Option<serde_json::Value>,
        chunks: Vec<(String, u64, String)>,
        /// Hits on the listener a redirected chunk must not reach.
        evil_hits: u64,
        /// Notified as soon as the stalled first cancel DELETE reaches the fixture.
        first_cancel_seen: std::sync::Arc<tokio::sync::Notify>,
        /// The stalled first cancel waits here until the test releases it.
        release_first_cancel: std::sync::Arc<tokio::sync::Barrier>,
        /// Notified as soon as a stalled start reaches the fixture.
        start_seen: std::sync::Arc<tokio::sync::Notify>,
        /// A stalled start waits here until the test releases it.
        release_start: std::sync::Arc<tokio::sync::Barrier>,
        /// Notified as soon as a stalled finish reaches the fixture.
        finish_seen: std::sync::Arc<tokio::sync::Notify>,
        /// A stalled finish waits here until the test releases it.
        release_finish: std::sync::Arc<tokio::sync::Barrier>,
    }

    impl Default for SessionLog {
        fn default() -> Self {
            Self {
                requests: Vec::new(),
                start: None,
                chunks: Vec::new(),
                evil_hits: 0,
                first_cancel_seen: std::sync::Arc::new(tokio::sync::Notify::new()),
                release_first_cancel: std::sync::Arc::new(tokio::sync::Barrier::new(2)),
                start_seen: std::sync::Arc::new(tokio::sync::Notify::new()),
                release_start: std::sync::Arc::new(tokio::sync::Barrier::new(2)),
                finish_seen: std::sync::Arc::new(tokio::sync::Notify::new()),
                release_finish: std::sync::Arc::new(tokio::sync::Barrier::new(2)),
            }
        }
    }

    async fn provider_on_kdrive_sessions(
        double: SessionDouble,
    ) -> (KDriveProvider, std::sync::Arc<std::sync::Mutex<SessionLog>>) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<SessionLog>> = Arc::default();
        let seen = Arc::clone(&log);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upload_url = if double.foreign_host {
            "https://upload.example.com".to_string()
        } else {
            base.clone()
        };
        let evil = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_base = format!("http://{}/stolen", evil.local_addr().unwrap());
        if double.redirect_chunk {
            let evil_log = Arc::clone(&log);
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = evil.accept().await else {
                        break;
                    };
                    evil_log.lock().unwrap().evil_hits += 1;
                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut sock).await;
                }
            });
        }
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                let upload_url = upload_url.clone();
                let evil_base = evil_base.clone();
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or_default().to_string();
                    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let (stall_release, stall_start_release, stall_finish_release) = {
                        let mut log = seen.lock().unwrap();
                        log.requests.push(format!("{method} {path}"));
                        let stall_cancel = double.stall_first_cancel
                            && method == "DELETE"
                            && path == "/2/drive/987654/upload/session/tok"
                            && log
                                .requests
                                .iter()
                                .filter(|request| {
                                    request.as_str() == "DELETE /2/drive/987654/upload/session/tok"
                                })
                                .count()
                                == 1;
                        let cancel_r = stall_cancel.then(|| {
                            log.first_cancel_seen.notify_one();
                            std::sync::Arc::clone(&log.release_first_cancel)
                        });
                        let start_r = (double.stall_start
                            && method == "POST"
                            && path == "/3/drive/987654/upload/session/start")
                            .then(|| {
                                log.start_seen.notify_one();
                                std::sync::Arc::clone(&log.release_start)
                            });
                        let finish_r = (double.stall_finish
                            && method == "POST"
                            && path == "/3/drive/987654/upload/session/tok/finish")
                            .then(|| {
                                log.finish_seen.notify_one();
                                std::sync::Arc::clone(&log.release_finish)
                            });
                        (cancel_r, start_r, finish_r)
                    };
                    if let Some(release) = stall_start_release {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            release.wait(),
                        )
                        .await;
                    }
                    if let Some(release) = stall_finish_release {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            release.wait(),
                        )
                        .await;
                    }
                    if let Some(release) = stall_release {
                        // A timeout only notices a test that never releases
                        // the reply. It does not order the reply and the abort.
                        let released = tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            release.wait(),
                        )
                        .await;
                        if released.is_err() {
                            return (
                                axum::http::StatusCode::GATEWAY_TIMEOUT,
                                "cancel reply was not released",
                            )
                                .into_response();
                        }
                        return axum::Json(serde_json::json!({ "result": "success", "data": true }))
                            .into_response();
                    }
                    let mut log = seen.lock().unwrap();
                    let ok = |data: serde_json::Value| {
                        axum::Json(serde_json::json!({ "result": "success", "data": data }))
                            .into_response()
                    };
                    match (method.as_str(), path.as_str()) {
                        ("POST", "/3/drive/987654/upload") => {
                            ok(serde_json::json!({ "id": 5, "name": "small.bin" }))
                        }
                        ("POST", "/3/drive/987654/upload/session/start") => {
                            log.start = serde_json::from_slice(&body).ok();
                            if double.refuse_start {
                                return (
                                    axum::http::StatusCode::BAD_REQUEST,
                                    r#"{"result":"error","error":{"code":"upload_destination_not_writable_error","description":"not writable"}}"#,
                                )
                                    .into_response();
                            }
                            ok(serde_json::json!({ "token": "tok", "upload_url": upload_url }))
                        }
                        ("POST", "/3/drive/987654/upload/session/tok/chunk") => {
                            let mut hash = kdrive_hex(xxhash_rust::xxh3::xxh3_64(&body));
                            log.chunks.push((query, body.len() as u64, hash.clone()));
                            if double.redirect_chunk {
                                return (
                                    axum::http::StatusCode::FOUND,
                                    [("location", evil_base)],
                                    "",
                                )
                                    .into_response();
                            }
                            if double.omit_chunk_hash {
                                return ok(serde_json::json!({}));
                            }
                            if double.alter_chunk {
                                hash = "0123456789abcdef".to_string();
                            }
                            ok(serde_json::json!({ "hash": format!("xxh3:{hash}") }))
                        }
                        ("POST", "/3/drive/987654/upload/session/tok/finish") => {
                            if double.oversized_finish {
                                return (axum::http::StatusCode::OK, "x".repeat(70_000))
                                    .into_response();
                            }
                            if double.short_finish_digest {
                                return ok(serde_json::json!({
                                    "token": "tok",
                                    "file": { "id": 77, "hash": "N:xxh3:ab" }
                                }));
                            }
                            let finishes =
                                log.requests.iter().filter(|r| r.ends_with("/finish")).count();
                            if let Some(wait) = double.finish_429_once.filter(|_| finishes == 1) {
                                return (
                                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                                    [("retry-after", wait)],
                                    r#"{"result":"error","error":{"code":"too_many_requests"}}"#,
                                )
                                    .into_response();
                            }
                            if double.omit_finish_result {
                                return axum::Json(serde_json::json!({
                                    "data": { "token": "tok", "file": { "id": 77, "hash": "N:xxh3:ab" } }
                                }))
                                .into_response();
                            }
                            if let Some(code) = double.finish_status {
                                let description = if double.echo_token {
                                    "refused SYNTHETICTOKEN9"
                                } else {
                                    "refused"
                                };
                                return (
                                    axum::http::StatusCode::from_u16(code).unwrap(),
                                    format!(
                                        r#"{{"result":"error","error":{{"code":"session_error","description":"{description}"}}}}"#
                                    ),
                                )
                                    .into_response();
                            }
                            // kDrive assembles the file by chunk number, whatever
                            // order the chunks arrived in. A chunk sent again with
                            // the same bytes is taken; with other bytes the finish
                            // is refused (seen live on 2026-12-11).
                            let mut by_number: std::collections::BTreeMap<u64, String> =
                                std::collections::BTreeMap::new();
                            for (query, _, hash) in &log.chunks {
                                let number = query
                                    .split('&')
                                    .find_map(|kv| kv.strip_prefix("chunk_number="))
                                    .and_then(|n| n.parse().ok())
                                    .expect("chunk_number in the chunk query");
                                if by_number.insert(number, hash.clone()).is_some_and(|h| &h != hash) {
                                    return (
                                        axum::http::StatusCode::BAD_REQUEST,
                                        r#"{"result":"error","error":{"code":"upload_error","description":"Some chunk with the same id do not have the same hash"}}"#,
                                    )
                                        .into_response();
                                }
                            }
                            let hashes: Vec<String> = by_number.into_values().collect();
                            let stored = if double.alter_file {
                                "fedcba9876543210".to_string()
                            } else {
                                kdrive_nested_hash(&hashes)
                            };
                            let hash = if double.empty_finish_hash {
                                serde_json::Value::String(String::new())
                            } else {
                                serde_json::Value::String(format!("N:xxh3:{stored}"))
                            };
                            ok(serde_json::json!({
                                "token": "tok",
                                "file": { "id": 77, "hash": hash }
                            }))
                        }
                        ("GET", "/2/drive/987654/files/77/hash") if double.lookup_mismatch => {
                            ok(serde_json::json!({ "hash": "N:xxh3:aaaaaaaaaaaaaaaa" }))
                        }
                        ("DELETE", "/2/drive/987654/upload/session/tok")
                            if double.cancel_empty_json =>
                        {
                            (axum::http::StatusCode::OK, "{}").into_response()
                        }
                        ("DELETE", "/2/drive/987654/upload/session/tok")
                            if double.cancel_http_ok_but_garbage =>
                        {
                            (
                                axum::http::StatusCode::OK,
                                "<html>gateway</html>",
                            )
                                .into_response()
                        }
                        ("DELETE", "/2/drive/987654/upload/session/tok")
                            if double.cancel_http_ok_but_error =>
                        {
                            (
                                axum::http::StatusCode::OK,
                                r#"{"result":"error","error":{"code":"upload_error","description":"no"}}"#,
                            )
                                .into_response()
                        }
                        ("DELETE", "/2/drive/987654/upload/session/tok") if double.refuse_cancel => {
                            (
                                axum::http::StatusCode::BAD_REQUEST,
                                r#"{"result":"error","error":{"code":"upload_error","description":"invalid_upload_token_error"}}"#,
                            )
                                .into_response()
                        }
                        ("DELETE", "/2/drive/987654/upload/session/tok")
                            if log
                                .requests
                                .iter()
                                .filter(|r| r.as_str() == "DELETE /2/drive/987654/upload/session/tok")
                                .count()
                                > 1 =>
                        {
                            (
                                axum::http::StatusCode::BAD_REQUEST,
                                r#"{"result":"error","error":{"code":"invalid_upload_token_error","description":"The provided upload token is invalid"}}"#,
                            )
                                .into_response()
                        }
                        ("DELETE", "/2/drive/987654/files/77") if double.trash_empty_json => {
                            (axum::http::StatusCode::OK, "{}").into_response()
                        }
                        ("DELETE", "/2/drive/987654/files/77") if double.trash_502 => (
                            axum::http::StatusCode::BAD_GATEWAY,
                            "bad gateway",
                        )
                            .into_response(),
                        ("DELETE", "/2/drive/987654/files/77") if double.trash_result_error => (
                            axum::http::StatusCode::OK,
                            r#"{"result":"error","error":{"code":"not_allowed","description":"no"}}"#,
                        )
                            .into_response(),
                        ("DELETE", "/2/drive/987654/files/77") if double.refuse_trash => (
                            axum::http::StatusCode::FORBIDDEN,
                            r#"{"result":"error","error":{"code":"permission_denied","description":"no"}}"#,
                        )
                            .into_response(),
                        ("DELETE", "/2/drive/987654/upload/session/tok")
                        | ("DELETE", "/2/drive/987654/files/77") => ok(serde_json::json!(true)),
                        _ => (axum::http::StatusCode::NOT_FOUND, "{}").into_response(),
                    }
                }
            },
        ));
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(base);
        (provider, log)
    }

    /// A sparse local file of `len` bytes.
    fn sparse_file(len: u64) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(len).unwrap();
        file
    }

    fn requests(log: &std::sync::Mutex<SessionLog>) -> Vec<String> {
        log.lock().unwrap().requests.clone()
    }

    #[tokio::test]
    async fn a_file_of_one_chunk_is_one_post() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE);
        provider
            .upload(file.path().to_str().unwrap(), "/small.bin", None)
            .await
            .expect("one POST");
        assert_eq!(requests(&log), ["POST /3/drive/987654/upload"]);
    }

    #[tokio::test]
    async fn a_file_past_one_chunk_goes_through_a_session() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let updates: std::sync::Arc<std::sync::Mutex<Vec<(u64, u64)>>> = Default::default();
        let recorded = std::sync::Arc::clone(&updates);
        provider
            .upload(
                file.path().to_str().unwrap(),
                "/big.bin",
                Some(Box::new(move |sent, of| {
                    recorded.lock().unwrap().push((sent, of))
                })),
            )
            .await
            .expect("session upload");

        assert_eq!(
            requests(&log),
            [
                "POST /3/drive/987654/upload/session/start",
                "POST /3/drive/987654/upload/session/tok/chunk",
                "POST /3/drive/987654/upload/session/tok/chunk",
                "POST /3/drive/987654/upload/session/tok/finish",
            ]
        );
        let log = log.lock().unwrap();
        let start = log.start.as_ref().expect("start body");
        assert_eq!(start["conflict"], "version");
        assert_eq!(start["directory_id"], "1");
        assert_eq!(start["file_name"], "big.bin");
        assert_eq!(start["total_chunks"], 2);
        assert_eq!(start["total_size"], total);
        let chunks: Vec<(&str, u64)> = log.chunks.iter().map(|c| (c.0.as_str(), c.1)).collect();
        assert_eq!(
            chunks,
            [
                (
                    "chunk_number=1&chunk_size=67108864&with=hash",
                    KDRIVE_CHUNK_SIZE
                ),
                ("chunk_number=2&chunk_size=5&with=hash", 5),
            ]
        );
        let updates = updates.lock().unwrap();
        assert!(updates.contains(&(KDRIVE_CHUNK_SIZE, total)), "{updates:?}");
        assert_eq!(updates.last(), Some(&(total, total)));
    }

    #[tokio::test]
    async fn a_chunk_kdrive_read_altered_cancels_the_session() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            alter_chunk: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("an altered chunk is an error");
        assert!(
            matches!(err, ProviderError::TransferFailed(ref m) if m.contains("altered")),
            "{err:?}"
        );
        assert_eq!(
            requests(&log),
            [
                "POST /3/drive/987654/upload/session/start",
                "POST /3/drive/987654/upload/session/tok/chunk",
                "DELETE /2/drive/987654/upload/session/tok",
            ]
        );
    }

    #[tokio::test]
    async fn a_chunked_upload_refuses_to_commit_a_file_rewritten_between_chunks() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let path_for_cb = file.path().to_path_buf();
        let rewritten = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rewritten_cb = std::sync::Arc::clone(&rewritten);

        // Rewrite the local file between chunk 1 and chunk 2 while keeping its
        // exact byte size unchanged (and moving its mtime forward).
        let on_progress: Box<dyn Fn(u64, u64) + Send + Sync> = Box::new(move |sent, _| {
            if sent == KDRIVE_CHUNK_SIZE
                && !rewritten_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path_for_cb)
                    .expect("reopen local file for rewrite");
                std::io::Write::write_all(&mut f, b"REWRITTEN").expect("rewrite bytes");
                f.set_len(total).expect("keep exact size");
                let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
                f.set_modified(bumped).expect("move mtime");
            }
        });

        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", Some(on_progress))
            .await
            .expect_err("rewriting the source file mid-upload must refuse commit");
        assert!(
            rewritten.load(std::sync::atomic::Ordering::SeqCst),
            "rewrite hook must have fired after chunk 1"
        );
        assert!(
            matches!(
                &err,
                ProviderError::TransferFailed(msg)
                    if msg.contains(super::super::upload_source::UPLOAD_SOURCE_CHANGED_MARKER)
            ),
            "error must name the source change: {err:?}"
        );
        let reqs = requests(&log);
        assert!(
            !reqs.iter().any(|r| r.contains("/finish")),
            "no finish request may reach kDrive after a source rewrite: {reqs:?}"
        );
        assert!(
            reqs.iter()
                .any(|r| r == "DELETE /2/drive/987654/upload/session/tok"),
            "session must be cancelled when the source changes: {reqs:?}"
        );
    }

    #[tokio::test]
    async fn a_chunk_host_outside_infomaniak_gets_no_chunk() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            foreign_host: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a foreign host is refused");
        assert!(matches!(err, ProviderError::TransferFailed(_)), "{err:?}");
        assert_eq!(
            requests(&log),
            [
                "POST /3/drive/987654/upload/session/start",
                "DELETE /2/drive/987654/upload/session/tok",
            ]
        );
    }

    #[test]
    fn chunks_go_only_to_an_https_infomaniak_host() {
        let provider = test_provider();
        for allowed in [
            "https://upload.infomaniak.com",
            "https://kdrive-upload-01.infomaniak.com:443",
            "https://infomaniak.com",
        ] {
            assert!(provider.chunk_host_allowed(allowed), "{allowed}");
        }
        for refused in [
            "http://upload.infomaniak.com",
            "https://infomaniak.com.example.net",
            "https://evilinfomaniak.com",
            "https://user@upload.infomaniak.com",
            "not a url",
        ] {
            assert!(!provider.chunk_host_allowed(refused), "{refused}");
        }
    }

    #[tokio::test]
    async fn a_stored_file_that_does_not_match_its_chunks_goes_to_the_trash() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            alter_file: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a mismatched file is an error");
        assert!(
            matches!(err, ProviderError::TransferFailed(ref m) if m.contains("trash")),
            "{err:?}"
        );
        assert_eq!(
            requests(&log).last().map(String::as_str),
            Some("DELETE /2/drive/987654/files/77")
        );
    }

    #[tokio::test]
    async fn a_short_finish_digest_sends_no_trash() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            short_finish_digest: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect("a short digest is not a mismatch");
        assert!(
            !requests(&log)
                .iter()
                .any(|request| request.contains("/files/77")),
            "{:?}",
            requests(&log)
        );
    }

    #[tokio::test]
    async fn an_oversized_finish_is_unconfirmed_and_left_alone() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            oversized_finish: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("an oversized finish is not a receipt");
        // A body that was read and was not JSON says the answer names no
        // file. Only a body the cap refused takes the unread-body path.
        assert!(
            err.to_string().contains("body could not be read"),
            "{err:?}"
        );
        assert!(super::super::was_applied(&err), "{err:?}");
        assert!(
            !requests(&log)
                .iter()
                .any(|request| request.contains("DELETE")),
            "{:?}",
            requests(&log)
        );
    }

    #[tokio::test]
    async fn a_trash_answer_without_success_does_not_claim_the_file_moved() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            alter_file: true,
            trash_result_error: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a mismatched file is an error");
        let text = err.to_string();
        assert!(!text.contains("moved to the kDrive trash"), "{text}");
        assert!(text.contains("left in place"), "{text}");
        assert!(
            requests(&log)
                .iter()
                .any(|request| request == "DELETE /2/drive/987654/files/77"),
            "{:?}",
            requests(&log)
        );
    }

    #[tokio::test]
    async fn disconnect_waits_for_a_pre_finish_cancel() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            stall_first_cancel: true,
            ..Default::default()
        })
        .await;
        let session = KDriveChunkSession {
            token: "tok".to_string(),
            upload_url: provider.api_base().to_string(),
            part: KDRIVE_CHUNK_SIZE,
            total: KDRIVE_CHUNK_SIZE + 5,
        };
        {
            let _guard = ChunkSessionGuard::arm(provider.clone(), session);
        }
        let (cancel_seen, release) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.first_cancel_seen),
                std::sync::Arc::clone(&guard.release_first_cancel),
            )
        };
        let disconnect = tokio::spawn(async move { provider.disconnect().await });
        tokio::time::timeout(std::time::Duration::from_secs(5), cancel_seen.notified())
            .await
            .expect("cancel DELETE was received before timeout");
        assert!(
            !disconnect.is_finished(),
            "disconnect returned before the cancel reply"
        );
        assert!(
            requests(&log)
                .iter()
                .any(|request| request.contains("DELETE")),
            "{:?}",
            requests(&log)
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), release.wait())
            .await
            .expect("cancel reply release handshake completed");
        disconnect
            .await
            .expect("disconnect task")
            .expect("disconnect");
    }

    #[tokio::test]
    async fn a_cancel_answered_200_with_empty_json_is_not_confirmed() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            finish_status: Some(400),
            cancel_empty_json: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("refused finish with unconfirmed cancel");
        let text = format!("{err}");
        assert!(text.contains("could not be confirmed"), "{text}");
        assert!(!text.contains("was cancelled"), "{text}");
        assert!(cancelled(&log));
    }

    #[tokio::test]
    async fn a_trash_with_lost_ack_tells_user_to_check_destination_and_trash() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            alter_file: true,
            trash_502: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("hash mismatch with 502 trash");
        let text = format!("{err}");
        assert!(
            text.contains("check both the destination folder and the kDrive trash"),
            "{text}"
        );
        assert!(!text.contains("left in place"), "{text}");
        assert!(!text.contains("moved to the kDrive trash"), "{text}");
        assert!(requests(&log)
            .iter()
            .any(|request| request == "DELETE /2/drive/987654/files/77"));

        // Also check literal lost/ambiguous 200 acknowledgement (`{}`).
        let (mut provider_empty, log_empty) = provider_on_kdrive_sessions(SessionDouble {
            alter_file: true,
            trash_empty_json: true,
            ..Default::default()
        })
        .await;
        let err_empty = provider_empty
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("hash mismatch with empty 200 trash ack");
        let text_empty = format!("{err_empty}");
        assert!(
            text_empty.contains("check both the destination folder and the kDrive trash"),
            "{text_empty}"
        );
        assert!(!text_empty.contains("left in place"), "{text_empty}");
        assert!(requests(&log_empty)
            .iter()
            .any(|request| request == "DELETE /2/drive/987654/files/77"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_a_refused_finish_during_cancel_cancels_again() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            finish_status: Some(400),
            stall_first_cancel: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let path = file.path().to_str().unwrap().to_string();
        let (cancel_seen, release) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.first_cancel_seen),
                std::sync::Arc::clone(&guard.release_first_cancel),
            )
        };
        let queue = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        provider.set_finish_dispatch_signal(Some(std::sync::Arc::clone(&queue)));
        let mark = std::sync::Arc::clone(&provider.finish_in_flight);
        let upload = tokio::spawn(async move { provider.upload(&path, "/big.bin", None).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), cancel_seen.notified())
            .await
            .expect("first cancel after refused finish reached fixture");
        for (who, flag) in [("the upload", &mark), ("the queue", &queue)] {
            assert!(
                !flag.load(std::sync::atomic::Ordering::SeqCst),
                "a refused finish still counts as sent for {who}"
            );
        }
        upload.abort();
        let started = std::time::Instant::now();
        loop {
            let deletes = requests(&log)
                .iter()
                .filter(|request| request.contains("DELETE"))
                .count();
            if deletes >= 2 {
                break;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "dropping refused-finish cancel left deletes={deletes}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), release.wait())
            .await
            .expect("first cancel reply released");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacing_the_path_while_start_is_pending_is_refused_before_finish() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            stall_start: true,
            ..Default::default()
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.bin");
        let original_len = KDRIVE_CHUNK_SIZE + 5;
        let mut f = std::fs::File::create(&path).expect("create");
        std::io::Write::write_all(&mut f, &[0xAAu8; 64]).expect("write original header");
        f.set_len(original_len).expect("set_len");
        drop(f);
        let mut expected_chunk1 = vec![0u8; KDRIVE_CHUNK_SIZE as usize];
        expected_chunk1[..64].fill(0xAA);
        let expected_chunk1_hash = kdrive_hex(xxhash_rust::xxh3::xxh3_64(&expected_chunk1));
        let (start_seen, release_start) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.start_seen),
                std::sync::Arc::clone(&guard.release_start),
            )
        };
        let path_str = path.to_str().unwrap().to_string();
        let upload =
            tokio::spawn(async move { provider.upload(&path_str, "/big.bin", None).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), start_seen.notified())
            .await
            .expect("start request reached fixture");
        // Replace the pathname with a SHORTER file containing different bytes
        // while start is pending: opening after start would hit UnexpectedEof
        // (and even a longer replacement would hash 0xBB instead of 0xAA).
        let replacement = dir.path().join("shorter.bin");
        let mut rf = std::fs::File::create(&replacement).expect("create replacement");
        std::io::Write::write_all(&mut rf, &[0xBBu8; 64]).expect("write replacement header");
        rf.set_len(KDRIVE_CHUNK_SIZE - 100)
            .expect("set_len replacement");
        drop(rf);
        #[cfg(windows)]
        std::fs::remove_file(&path).expect("remove");
        std::fs::rename(&replacement, &path).expect("rename");
        tokio::time::timeout(std::time::Duration::from_secs(5), release_start.wait())
            .await
            .expect("start released");
        let err = upload
            .await
            .expect("upload task")
            .expect_err("replacing the source path must refuse commit");
        assert!(
            err.to_string()
                .contains(super::super::upload_source::UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
        let guard = log.lock().unwrap();
        let declared_size = guard.start.as_ref().and_then(|v| v["total_size"].as_u64());
        assert_eq!(declared_size, Some(original_len));
        assert_eq!(
            guard.chunks.first().map(|c| c.2.as_str()),
            Some(expected_chunk1_hash.as_str()),
            "chunk 1 must come from the originally opened file, not the replacement"
        );
        drop(guard);
        let reqs = requests(&log);
        assert!(
            !reqs.iter().any(|r| r.contains("/finish")),
            "path replacement must not reach finish: {reqs:?}"
        );
        assert!(cancelled(&log), "path replacement must cancel: {reqs:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_direct_upload_during_finish_marks_finish_in_flight_and_sends_no_delete() {
        let (provider, log) = provider_on_kdrive_sessions(SessionDouble {
            stall_finish: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let path = file.path().to_str().unwrap().to_string();
        let (finish_seen, release_finish) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.finish_seen),
                std::sync::Arc::clone(&guard.release_finish),
            )
        };
        let mut upload_provider = provider.clone();
        let upload =
            tokio::spawn(async move { upload_provider.upload(&path, "/big.bin", None).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), finish_seen.notified())
            .await
            .expect("finish reached fixture");
        upload.abort();
        let _ = upload.await;
        assert!(
            provider.finish_was_in_flight(),
            "finish_was_in_flight must be true after drop during finish"
        );
        // A dropped guard's cancel runs on its own task: `disconnect` waits
        // for every one, so the check below sees any DELETE it would send.
        provider
            .clone()
            .disconnect()
            .await
            .expect("disconnect waits for cancels");
        assert!(
            !requests(&log).iter().any(|r| r.contains("DELETE")),
            "dropping during finish must not send DELETE: {:?}",
            requests(&log)
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), release_finish.wait())
            .await
            .expect("finish released");

        // Pre-dispatch guard check: if finish has NOT been dispatched yet
        // (`finish_in_flight == false`, e.g. interrupted during limiter wait),
        // dropping the guard MUST still cancel the session.
        let (mut pre_provider, pre_log) =
            provider_on_kdrive_sessions(SessionDouble::default()).await;
        pre_provider
            .finish_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let pre_session = KDriveChunkSession {
            token: "tok".to_string(),
            upload_url: pre_provider.api_base().to_string(),
            part: KDRIVE_CHUNK_SIZE,
            total: KDRIVE_CHUNK_SIZE + 5,
        };
        {
            let mut pre_guard = ChunkSessionGuard::arm(pre_provider.clone(), pre_session);
            pre_guard.skip_once(std::sync::Arc::clone(&pre_provider.finish_in_flight));
        }
        pre_provider.disconnect().await.expect("disconnect");
        assert!(!pre_provider.finish_was_in_flight());
        assert!(
            requests(&pre_log).iter().any(|r| r.contains("DELETE")),
            "pre-dispatch drop must still send DELETE: {:?}",
            requests(&pre_log)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batch_kdrive_502_finish_leaves_session_alone_and_400_aborts() {
        use crate::provider_transfer_executor::{
            ProviderExecutorSessionModel, ProviderUploadExecutor,
        };
        use crate::transfer_dag_batch::execute_batch_dag;
        use crate::transfer_domain::{
            default_transfer_max_backlog, TransferBatchConfig, TransferDirection, TransferEntry,
        };
        use crate::transfer_event_sink::{NoopTransferSink, TransferEventSink};
        use crate::transfer_orchestrator::TransferBatch;
        use crate::transfer_settings::{ResolvedDownloadSegments, ResolvedTransferSettings};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let local_path = file.path().to_str().unwrap().to_string();
        let file_size = KDRIVE_CHUNK_SIZE + 5;
        let runtime_settings = ResolvedTransferSettings {
            requested_max_concurrent: 1,
            max_concurrent: 1,
            retry_count: 0,
            timeout_seconds: 30,
            download_segments: ResolvedDownloadSegments::explicit(1),
            sftp_download_preset: None,
        };

        // Case 1: 502 on finish through real ProviderUploadExecutor -> 1 finish, 0 DELETE.
        let (provider_502, log_502) = provider_on_kdrive_sessions(SessionDouble {
            finish_status: Some(502),
            ..Default::default()
        })
        .await;
        let caps_502 = provider_502.transfer_capabilities();
        let sink_502: Arc<dyn TransferEventSink> = Arc::new(NoopTransferSink);
        let exec_502 = Arc::new(ProviderUploadExecutor::new(
            Arc::clone(&sink_502),
            Arc::new(Mutex::new(Some(
                Box::new(provider_502) as Box<dyn StorageProvider>
            ))),
            runtime_settings.clone(),
            None,
            tokio_util::sync::CancellationToken::new(),
            ProviderExecutorSessionModel::locked(Some(ProviderType::KDrive)),
            caps_502,
        ));
        let batch_502 = TransferBatch {
            id: "kdrive-502".to_string(),
            display_name: "kDrive 502".to_string(),
            direction: TransferDirection::Upload,
            config: TransferBatchConfig {
                max_concurrent: 1,
                max_retries: 0,
                timeout_ms: 30_000,
                max_backlog: default_transfer_max_backlog(),
                schedule: Default::default(),
            },
            entries: vec![TransferEntry {
                id: "e502".to_string(),
                display_name: "big.bin".to_string(),
                local_path: local_path.clone(),
                remote_path: "/big.bin".to_string(),
                size: file_size,
                modified: None,
            }],
        };
        let res_502 = execute_batch_dag(
            sink_502,
            batch_502,
            exec_502,
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(res_502.failed, 1);
        assert_eq!(
            requests(&log_502)
                .iter()
                .filter(|r| r.ends_with("/finish"))
                .count(),
            1
        );
        assert!(
            !requests(&log_502).iter().any(|r| r.contains("DELETE")),
            "502 finish must not send DELETE: {:?}",
            requests(&log_502)
        );

        // Case 2: 400 definite refusal through real ProviderUploadExecutor -> 1 finish, >=1 DELETE.
        let (provider_400, log_400) = provider_on_kdrive_sessions(SessionDouble {
            finish_status: Some(400),
            ..Default::default()
        })
        .await;
        let caps_400 = provider_400.transfer_capabilities();
        let sink_400: Arc<dyn TransferEventSink> = Arc::new(NoopTransferSink);
        let exec_400 = Arc::new(ProviderUploadExecutor::new(
            Arc::clone(&sink_400),
            Arc::new(Mutex::new(Some(
                Box::new(provider_400) as Box<dyn StorageProvider>
            ))),
            runtime_settings,
            None,
            tokio_util::sync::CancellationToken::new(),
            ProviderExecutorSessionModel::locked(Some(ProviderType::KDrive)),
            caps_400,
        ));
        let batch_400 = TransferBatch {
            id: "kdrive-400".to_string(),
            display_name: "kDrive 400".to_string(),
            direction: TransferDirection::Upload,
            config: TransferBatchConfig {
                max_concurrent: 1,
                max_retries: 0,
                timeout_ms: 30_000,
                max_backlog: default_transfer_max_backlog(),
                schedule: Default::default(),
            },
            entries: vec![TransferEntry {
                id: "e400".to_string(),
                display_name: "big.bin".to_string(),
                local_path,
                remote_path: "/big.bin".to_string(),
                size: file_size,
                modified: None,
            }],
        };
        let res_400 = execute_batch_dag(
            sink_400,
            batch_400,
            exec_400,
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await;
        assert_eq!(res_400.failed, 1);
        assert_eq!(
            requests(&log_400)
                .iter()
                .filter(|r| r.ends_with("/finish"))
                .count(),
            1
        );
        assert!(
            requests(&log_400).iter().any(|r| r.contains("DELETE")),
            "400 refusal must cancel session: {:?}",
            requests(&log_400)
        );
    }

    /// File errors a batch reported, by message.
    #[derive(Default)]
    struct FileErrors(std::sync::Mutex<Vec<String>>);

    impl crate::transfer_event_sink::TransferEventSink for FileErrors {
        fn emit_transfer_event(&self, event: crate::TransferEvent) {
            if event.event_type == "file_error" {
                self.0
                    .lock()
                    .unwrap()
                    .push(event.message.unwrap_or_default());
            }
        }
    }

    /// One two-chunk kDrive file through the real `ProviderUploadExecutor`
    /// and `execute_batch_dag`, on its own task.
    fn spawn_kdrive_batch(
        provider: KDriveProvider,
        cancel_token: tokio_util::sync::CancellationToken,
        errors: std::sync::Arc<FileErrors>,
        local_path: String,
        file_size: u64,
    ) -> tokio::task::JoinHandle<crate::transfer_domain::TransferBatchResult> {
        use crate::provider_transfer_executor::{
            ProviderExecutorSessionModel, ProviderUploadExecutor,
        };
        use crate::transfer_dag_batch::execute_batch_dag;
        use crate::transfer_domain::{
            default_transfer_max_backlog, TransferBatchConfig, TransferDirection, TransferEntry,
        };
        use crate::transfer_event_sink::TransferEventSink;
        use crate::transfer_orchestrator::TransferBatch;
        use crate::transfer_settings::{ResolvedDownloadSegments, ResolvedTransferSettings};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let caps = provider.transfer_capabilities();
        let sink: Arc<dyn TransferEventSink> = errors;
        let executor = Arc::new(ProviderUploadExecutor::new(
            Arc::clone(&sink),
            Arc::new(tokio::sync::Mutex::new(Some(
                Box::new(provider) as Box<dyn StorageProvider>
            ))),
            ResolvedTransferSettings {
                requested_max_concurrent: 1,
                max_concurrent: 1,
                retry_count: 0,
                timeout_seconds: 30,
                download_segments: ResolvedDownloadSegments::explicit(1),
                sftp_download_preset: None,
            },
            None,
            cancel_token,
            ProviderExecutorSessionModel::locked(Some(ProviderType::KDrive)),
            caps,
        ));
        let batch = TransferBatch {
            id: "kdrive-batch".to_string(),
            display_name: "kDrive batch".to_string(),
            direction: TransferDirection::Upload,
            config: TransferBatchConfig {
                max_concurrent: 1,
                max_retries: 0,
                timeout_ms: 30_000,
                max_backlog: default_transfer_max_backlog(),
                schedule: Default::default(),
            },
            entries: vec![TransferEntry {
                id: "e1".to_string(),
                display_name: "big.bin".to_string(),
                local_path,
                remote_path: "/big.bin".to_string(),
                size: file_size,
                modified: None,
            }],
        };
        tokio::spawn(async move {
            execute_batch_dag(
                sink,
                batch,
                executor,
                Arc::new(AtomicBool::new(false)),
                None,
            )
            .await
        })
    }

    /// Watch the request log for `window`, returning as soon as a DELETE
    /// shows up. An abort is spawned the moment its guard drops, so a window
    /// this long is far more than the fixture needs; the pre-dispatch cases
    /// below are the control that shows a DELETE does arrive within it.
    async fn delete_within(
        log: &std::sync::Mutex<SessionLog>,
        window: std::time::Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + window;
        loop {
            if requests(log).iter().any(|r| r.contains("DELETE")) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    const ABORT_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batch_kdrive_cancel_and_drop_during_finish_do_not_abort() {
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let local_path = file.path().to_str().unwrap().to_string();
        let file_size = KDRIVE_CHUNK_SIZE + 5;

        // Hard stop while the finish is on the wire: no DELETE, and the user
        // is told to check the destination, not that the upload was cancelled.
        let (provider, log) = provider_on_kdrive_sessions(SessionDouble {
            stall_finish: true,
            ..Default::default()
        })
        .await;
        let (finish_seen, release_finish) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.finish_seen),
                std::sync::Arc::clone(&guard.release_finish),
            )
        };
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let errors = std::sync::Arc::new(FileErrors::default());
        let batch = spawn_kdrive_batch(
            provider,
            cancel_token.clone(),
            std::sync::Arc::clone(&errors),
            local_path.clone(),
            file_size,
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), finish_seen.notified())
            .await
            .expect("finish reached fixture");
        cancel_token.cancel();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), batch)
            .await
            .expect("batch finished after cancel")
            .expect("batch task");
        assert_eq!(res.failed, 1);
        assert!(
            !delete_within(&log, ABORT_WINDOW).await,
            "cancelling during finish must not send DELETE: {:?}",
            requests(&log)
        );
        let unconfirmed = crate::transfer_domain::user_facing_transfer_failure_message(
            &crate::transfer_domain::TransferFailureKind::SessionUnconfirmed,
        );
        assert_eq!(
            errors.0.lock().unwrap().as_slice(),
            [unconfirmed.to_string()],
            "a stop during finish must report the unconfirmed finish"
        );
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), release_finish.wait()).await;

        // The batch task destroyed while the finish is on the wire: the abort
        // guard must not schedule a DELETE either.
        let (provider, log) = provider_on_kdrive_sessions(SessionDouble {
            stall_finish: true,
            ..Default::default()
        })
        .await;
        let (finish_seen, release_finish) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.finish_seen),
                std::sync::Arc::clone(&guard.release_finish),
            )
        };
        let batch = spawn_kdrive_batch(
            provider,
            tokio_util::sync::CancellationToken::new(),
            std::sync::Arc::new(FileErrors::default()),
            local_path,
            file_size,
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), finish_seen.notified())
            .await
            .expect("finish reached fixture for drop");
        batch.abort();
        let _ = batch.await;
        assert!(
            !delete_within(&log, ABORT_WINDOW).await,
            "dropping batch during finish must not send DELETE: {:?}",
            requests(&log)
        );
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), release_finish.wait()).await;
    }

    /// The other half of the property: before the finish is built (where the
    /// request limiter waits), a stop or a destroyed task still aborts the
    /// session, and no finish is ever sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batch_kdrive_cancel_and_drop_before_finish_dispatch_still_abort() {
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let local_path = file.path().to_str().unwrap().to_string();
        let file_size = KDRIVE_CHUNK_SIZE + 5;

        for destroy in [false, true] {
            let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
            let gate =
                std::sync::Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
            provider.pre_finish_gate = Some(std::sync::Arc::clone(&gate));
            let cancel_token = tokio_util::sync::CancellationToken::new();
            let errors = std::sync::Arc::new(FileErrors::default());
            let batch = spawn_kdrive_batch(
                provider,
                cancel_token.clone(),
                std::sync::Arc::clone(&errors),
                local_path.clone(),
                file_size,
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), gate.0.notified())
                .await
                .expect("finish reached the pre-dispatch wait");
            if destroy {
                batch.abort();
                let _ = batch.await;
            } else {
                cancel_token.cancel();
                let res = tokio::time::timeout(std::time::Duration::from_secs(10), batch)
                    .await
                    .expect("batch finished after cancel")
                    .expect("batch task");
                assert_eq!(res.failed, 1);
                let reported = errors.0.lock().unwrap().clone();
                assert_eq!(
                    reported,
                    [crate::transfer_multipart::cancelled_failure().message],
                    "a stop before dispatch is a plain cancellation"
                );
            }
            assert!(
                delete_within(&log, ABORT_WINDOW).await,
                "a session stopped before its finish must be aborted (destroy={destroy}): {:?}",
                requests(&log)
            );
            assert!(
                !requests(&log).iter().any(|r| r.ends_with("/finish")),
                "no finish may be sent once stopped (destroy={destroy}): {:?}",
                requests(&log)
            );
        }
    }

    /// Transfer sessions do not share finish state. A sibling upload resets
    /// its own flag at its start; with one flag for every clone, that reset
    /// let a drop during this session's finish send DELETE.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sibling_upload_cannot_clear_a_finish_in_flight() {
        let (primary, log) = provider_on_kdrive_sessions(SessionDouble {
            stall_finish: true,
            ..Default::default()
        })
        .await;
        let (finish_seen, release_finish) = {
            let guard = log.lock().unwrap();
            (
                std::sync::Arc::clone(&guard.finish_seen),
                std::sync::Arc::clone(&guard.release_finish),
            )
        };
        let mut first = primary.clone_for_transfer().expect("first session");
        let mut sibling = primary.clone_for_transfer().expect("second session");
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let path = file.path().to_str().unwrap().to_string();
        let upload = tokio::spawn(async move {
            let _ = first.upload(&path, "/big.bin", None).await;
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), finish_seen.notified())
            .await
            .expect("finish reached fixture");
        // The sibling's upload resets its finish state first thing, then fails
        // on a source that does not exist.
        let missing = file.path().with_extension("missing");
        assert!(sibling
            .upload(missing.to_str().unwrap(), "/other.bin", None)
            .await
            .is_err());
        upload.abort();
        let _ = upload.await;
        let mut primary = primary;
        primary
            .disconnect()
            .await
            .expect("disconnect waits for cancels");
        assert!(
            !requests(&log).iter().any(|r| r.contains("DELETE")),
            "a sibling must not expose a finish in flight to a DELETE: {:?}",
            requests(&log)
        );
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), release_finish.wait()).await;
    }

    #[tokio::test]
    async fn a_refused_start_in_the_root_says_where_to_write_and_opens_nothing() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            refuse_start: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("the root refuses");
        assert!(
            matches!(err, ProviderError::PermissionDenied(ref m) if m.contains("kDrive root is not writable")),
            "{err:?}"
        );
        assert_eq!(
            requests(&log),
            ["POST /3/drive/987654/upload/session/start"]
        );
    }

    #[tokio::test]
    async fn the_graph_session_checks_each_chunk_before_the_network() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let source = file.path().to_str().unwrap();
        let handle = provider
            .begin_multipart_upload("/big.bin", total, None, Some(source))
            .await
            .expect("begin");
        assert!(format!("{handle:?}").contains("<redacted>"));

        for (number, len) in [(2, 4), (3, 5), (0, 5)] {
            provider
                .upload_part(&handle, number, vec![0; len])
                .await
                .expect_err("a chunk the session does not expect");
        }
        assert!(log.lock().unwrap().chunks.is_empty());

        let last = provider
            .upload_part(&handle, 2, vec![0; 5])
            .await
            .expect("last chunk");
        let err = provider
            .complete_multipart_upload(handle.clone(), vec![last.clone()])
            .await
            .expect_err("a missing chunk");
        assert!(matches!(err, ProviderError::TransferFailed(_)), "{err:?}");
        assert!(!requests(&log).iter().any(|r| r.ends_with("/finish")));
        // A session refused before it closes is cancelled, not left open.
        assert!(requests(&log)
            .iter()
            .any(|r| r == "DELETE /2/drive/987654/upload/session/tok"));
    }

    /// A session of two chunks sent through the graph, `last` first, its
    /// receipts handed to the finish as `receipts` orders them.
    async fn graph_session_of_two(
        double: SessionDouble,
        receipts: impl FnOnce(UploadedPart, UploadedPart) -> Vec<UploadedPart>,
    ) -> (
        Result<(), ProviderError>,
        std::sync::Arc<std::sync::Mutex<SessionLog>>,
    ) {
        let (mut provider, log) = provider_on_kdrive_sessions(double).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let source = file.path().to_str().unwrap();
        let handle = provider
            .begin_multipart_upload("/big.bin", total, None, Some(source))
            .await
            .expect("begin");
        let last = provider
            .upload_part(&handle, 2, vec![0; 5])
            .await
            .expect("last chunk");
        let first = provider
            .upload_part_body(
                &handle,
                1,
                PartBody::disk_slice(source, 0, KDRIVE_CHUNK_SIZE),
            )
            .await
            .expect("first chunk");
        let result = provider
            .complete_multipart_upload(handle, receipts(first, last))
            .await;
        (result, log)
    }

    fn finishes(log: &std::sync::Mutex<SessionLog>) -> usize {
        requests(log)
            .iter()
            .filter(|r| r.ends_with("/finish"))
            .count()
    }

    fn cancelled(log: &std::sync::Mutex<SessionLog>) -> bool {
        requests(log)
            .iter()
            .any(|r| r == "DELETE /2/drive/987654/upload/session/tok")
    }

    #[tokio::test]
    async fn the_finish_reads_the_receipts_by_chunk_number() {
        let (result, log) =
            graph_session_of_two(SessionDouble::default(), |first, last| vec![last, first]).await;
        result.expect("receipts in completion order");
        assert_eq!(finishes(&log), 1);
        assert!(!cancelled(&log));
    }

    #[tokio::test]
    async fn a_missing_or_repeated_receipt_cancels_the_session_unfinished() {
        type Pick = fn(UploadedPart, UploadedPart) -> Vec<UploadedPart>;
        let cases: [(&str, Pick); 3] = [
            ("missing", |first, _| vec![first]),
            ("repeated", |first, _| vec![first.clone(), first]),
            ("first missing", |_, last| vec![last]),
        ];
        for (tag, pick) in cases {
            let (result, log) = graph_session_of_two(SessionDouble::default(), pick).await;
            let err = result.expect_err(tag);
            assert!(
                matches!(&err, ProviderError::TransferFailed(m) if m.contains("not one for each chunk")),
                "{tag}: {err:?}"
            );
            assert_eq!(finishes(&log), 0, "{tag}");
            assert!(cancelled(&log), "{tag}");
        }
    }

    #[tokio::test]
    async fn a_refused_finish_is_sent_once_and_cancels_the_session() {
        let double = SessionDouble {
            finish_status: Some(400),
            ..SessionDouble::default()
        };
        let (result, log) = graph_session_of_two(double, |first, last| vec![first, last]).await;
        let err = result.expect_err("a refused finish");
        assert!(!super::super::was_applied(&err), "{err:?}");
        assert_eq!(finishes(&log), 1, "a 400 on the finish is not sent again");
        assert!(cancelled(&log));
        let text = format!("{err}");
        assert!(text.contains("was cancelled"), "{text}");
        assert!(
            text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_finish_answered_500_is_unconfirmed_and_left_alone() {
        let double = SessionDouble {
            finish_status: Some(500),
            ..SessionDouble::default()
        };
        let (result, log) = graph_session_of_two(double, |first, last| vec![first, last]).await;
        let err = result.expect_err("a 500 does not say the finish was refused");
        assert!(super::super::was_applied(&err), "{err:?}");
        let text = format!("{err}");
        assert!(text.contains("list its versions again"), "{text}");
        assert!(
            !text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
        assert_eq!(finishes(&log), 1);
        assert!(!cancelled(&log));
    }

    #[tokio::test]
    async fn a_finish_a_gateway_answered_is_unconfirmed_and_left_alone() {
        let double = SessionDouble {
            finish_status: Some(502),
            ..SessionDouble::default()
        };
        let (result, log) = graph_session_of_two(double, |first, last| vec![first, last]).await;
        let err = result.expect_err("a gateway answer");
        assert!(super::super::was_applied(&err), "{err:?}");
        assert_eq!(finishes(&log), 1);
        // kDrive may have closed the session and written the file: a cancel
        // could undo what it applied.
        assert!(!cancelled(&log));
    }

    /// Chunk 1 sent twice, `again` the bytes of the second copy, then the
    /// finish with the receipt of the copy sent last.
    async fn chunk_sent_twice(
        again: impl FnOnce(&str) -> PartBody,
    ) -> (
        Result<(), ProviderError>,
        std::sync::Arc<std::sync::Mutex<SessionLog>>,
    ) {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let source = file.path().to_str().unwrap();
        let handle = provider
            .begin_multipart_upload("/big.bin", total, None, Some(source))
            .await
            .expect("begin");
        provider
            .upload_part_body(
                &handle,
                1,
                PartBody::disk_slice(source, 0, KDRIVE_CHUNK_SIZE),
            )
            .await
            .expect("first copy");
        let first = provider
            .upload_part_body(&handle, 1, again(source))
            .await
            .expect("second copy");
        let last = provider
            .upload_part(&handle, 2, vec![0; 5])
            .await
            .expect("last chunk");
        let result = provider
            .complete_multipart_upload(handle, vec![first, last])
            .await;
        (result, log)
    }

    #[tokio::test]
    async fn a_chunk_sent_again_with_the_same_bytes_is_taken() {
        let (result, log) =
            chunk_sent_twice(|source| PartBody::disk_slice(source, 0, KDRIVE_CHUNK_SIZE)).await;
        result.expect("the same bytes twice");
        assert_eq!(finishes(&log), 1);
        assert!(!cancelled(&log));
    }

    #[tokio::test]
    async fn a_chunk_sent_again_with_other_bytes_fails_and_cancels() {
        let (result, log) =
            chunk_sent_twice(|_| PartBody::owned(vec![0xAB; KDRIVE_CHUNK_SIZE as usize])).await;
        let err = result.expect_err("kDrive refuses two copies that differ");
        assert!(!super::super::was_applied(&err), "{err:?}");
        assert!(
            format!("{err}").contains("file changed while it was being sent"),
            "{err}"
        );
        assert_eq!(finishes(&log), 1);
        assert!(cancelled(&log));
    }

    /// Only the gone-session code counts as cancelled: another 400, even one
    /// whose text names that code, stays an error.
    #[tokio::test]
    async fn a_cancel_kdrive_refuses_otherwise_is_an_error() {
        let double = SessionDouble {
            refuse_cancel: true,
            ..SessionDouble::default()
        };
        let (mut provider, _log) = provider_on_kdrive_sessions(double).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let handle = provider
            .begin_multipart_upload("/big.bin", total, None, file.path().to_str())
            .await
            .expect("begin");
        let err = provider
            .abort_multipart_upload(handle)
            .await
            .expect_err("a cancel kDrive refused");
        assert!(format!("{err}").contains("cancel failed"), "{err}");
    }

    #[tokio::test]
    async fn a_finish_kdrive_rate_limits_is_sent_again() {
        let double = SessionDouble {
            finish_429_once: Some("0"),
            ..SessionDouble::default()
        };
        let (result, log) = graph_session_of_two(double, |first, last| vec![first, last]).await;
        result.expect("a 429, then the finish");
        assert_eq!(finishes(&log), 2);
        assert!(!cancelled(&log));
    }

    /// While a refused finish waits to be sent again nothing is on its way: a
    /// stop there cancels the session, and is not told as unconfirmed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_while_a_refused_finish_waits_cancels_the_session() {
        use std::sync::atomic::Ordering::SeqCst;
        let (provider, log) = provider_on_kdrive_sessions(SessionDouble {
            // Long enough for the stop to land in the wait.
            finish_429_once: Some("20"),
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let path = file.path().to_str().unwrap().to_string();
        let mut upload_provider = provider.clone();
        let upload =
            tokio::spawn(async move { upload_provider.upload(&path, "/big.bin", None).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while finishes(&log) == 0 || provider.finish_in_flight.load(SeqCst) {
                assert!(finishes(&log) < 2, "sent again before the stop");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a refused finish no longer counts as sent");
        upload.abort();
        let _ = upload.await;
        // `disconnect` waits for the cancel the dropped upload sends.
        provider.clone().disconnect().await.expect("disconnect");
        assert_eq!(finishes(&log), 1);
        assert!(cancelled(&log), "{:?}", requests(&log));
        assert!(!provider.finish_was_in_flight());
    }

    /// The finish cancels a session it refuses, and the transfer graph then
    /// aborts the same upload: the second cancel finds no session, which is
    /// the outcome it asked for.
    #[tokio::test]
    async fn a_cancel_of_a_session_already_gone_succeeds() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let handle = provider
            .begin_multipart_upload("/big.bin", total, None, file.path().to_str())
            .await
            .expect("begin");
        provider
            .complete_multipart_upload(handle.clone(), Vec::new())
            .await
            .expect_err("no receipts");
        provider
            .abort_multipart_upload(handle)
            .await
            .expect("the session is gone already");
        let cancels = requests(&log)
            .iter()
            .filter(|r| r.as_str() == "DELETE /2/drive/987654/upload/session/tok")
            .count();
        assert_eq!(cancels, 2);
    }

    /// The session token sits in the path of the chunk, finish and cancel
    /// URLs; a request that cannot reach the server must not print it.
    #[tokio::test]
    async fn a_failed_session_request_keeps_the_token_out_of_its_error() {
        let refused = crate::providers::http_retry::refusal::BoundRefusal::bind();
        let closed = format!("http://{}", refused.addr());
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(closed.clone());
        let token = "SESSIONTOKEN0123456789";
        let total = KDRIVE_CHUNK_SIZE + 5;
        let session = KDriveChunkSession {
            token: token.to_string(),
            upload_url: closed,
            part: KDRIVE_CHUNK_SIZE,
            total,
        };
        let chunk = provider
            .send_chunk(&session, 2, PartBody::owned(vec![0; 5]))
            .await
            .expect_err("chunk to a closed port");
        let parts = [1, 2].map(|part_number| UploadedPart {
            part_number,
            etag: "00".to_string(),
        });
        let finish = provider
            .finish_chunk_session(&session, &parts)
            .await
            .expect_err("finish to a closed port");
        let cancel = provider
            .cancel_chunk_session(&session)
            .await
            .expect_err("cancel to a closed port");
        for (what, err) in [("chunk", chunk), ("finish", finish), ("cancel", cancel)] {
            let text = format!("{err} {err:?}");
            assert!(!text.contains(token), "{what}: {text}");
        }
    }

    #[test]
    fn chunk_sizes_follow_the_api_and_the_graph() {
        use crate::transfer_dag::{TransferCapabilities, TransferDirection, TransferGraphProfile};
        let total = KDRIVE_CHUNK_SIZE + 5;
        assert_eq!(
            kdrive_chunk_len(total, 1, KDRIVE_CHUNK_SIZE).unwrap(),
            KDRIVE_CHUNK_SIZE
        );
        assert_eq!(kdrive_chunk_len(total, 2, KDRIVE_CHUNK_SIZE).unwrap(), 5);
        assert!(kdrive_chunk_len(total, 0, KDRIVE_CHUNK_SIZE).is_err());
        assert!(kdrive_chunk_len(total, 3, KDRIVE_CHUNK_SIZE).is_err());
        assert!(kdrive_chunk_len(total, 1, KDRIVE_CHUNK_MIN - 1).is_err());
        assert!(kdrive_chunk_len(total, 1, KDRIVE_CHUNK_MAX + 1).is_err());
        assert!(kdrive_session_chunk(KDRIVE_CHUNK_MAX * KDRIVE_CHUNK_PARTS_MAX + 1).is_err());

        let caps = TransferCapabilities::from_provider_hints(
            ProviderType::KDrive,
            &kdrive_transfer_hints(),
            true,
        );
        for size in [
            KDRIVE_CHUNK_SIZE + 1,
            KDRIVE_CHUNK_SIZE * 3,
            KDRIVE_CHUNK_SIZE * KDRIVE_CHUNK_PARTS_MAX,
            KDRIVE_CHUNK_SIZE * KDRIVE_CHUNK_PARTS_MAX + 1,
            1000 * 1024 * 1024 * 1024,
        ] {
            let graph = TransferGraphProfile::resolve(TransferDirection::Upload, &caps, size);
            let part = kdrive_session_chunk(size).unwrap();
            assert_eq!(graph.preferred_chunk_size, part, "{size}");
            assert_eq!(
                graph.upload_parts as u64,
                kdrive_chunk_count(size, part),
                "{size}"
            );
        }
        let one_chunk =
            TransferGraphProfile::resolve(TransferDirection::Upload, &caps, KDRIVE_CHUNK_SIZE);
        assert_eq!(one_chunk.upload_parts, 1);
    }

    #[test]
    fn the_agent_default_and_a_provider_advertise_the_same_chunks() {
        let default = crate::agent_session::default_transfer_optimization_hints_for_provider(
            ProviderType::KDrive,
        );
        let live = test_provider().transfer_optimization_hints();
        assert!(default.supports_multipart && live.supports_multipart);
        assert_eq!(default.multipart_threshold, live.multipart_threshold);
        assert_eq!(default.multipart_part_size, live.multipart_part_size);
        assert_eq!(default.multipart_max_parallel, live.multipart_max_parallel);
        assert!(!live.supports_resume_upload && !live.supports_server_checksum);
    }

    #[test]
    fn kdrive_hashes_are_read_as_rclone_reads_them() {
        assert_eq!(
            kdrive_hex(xxhash_rust::xxh3::xxh3_64(b"")),
            "2d06800538d394c2"
        );
        assert_eq!(kdrive_parse_hash("N:xxh3:ABcd"), None);
        assert_eq!(kdrive_parse_hash("xxh3:12"), None);
        assert_eq!(
            kdrive_parse_hash("N:xxh3:0123456789abcdef"),
            Some(("0123456789abcdef".to_string(), true))
        );
        assert_eq!(kdrive_parse_hash("xxh3:"), None);
        assert_eq!(kdrive_parse_hash("xyz"), None);
        assert_eq!(
            kdrive_nested_hash(&["ab".to_string(), "cd".to_string()]),
            kdrive_hex(xxhash_rust::xxh3::xxh3_64(b"abcd"))
        );
    }

    #[test]
    fn a_transfer_worker_needs_a_connection() {
        let mut provider = test_provider();
        assert!(matches!(
            provider.clone_for_transfer(),
            Err(ProviderError::NotConnected)
        ));
        provider.connected = true;
        assert!(provider.clone_for_transfer().is_ok());
    }

    #[tokio::test]
    async fn a_chunk_without_a_hash_cancels_the_session_unfinished() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            omit_chunk_hash: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a receipt without a hash");
        assert!(format!("{err}").contains("without a hash"), "{err}");
        assert!(!requests(&log).iter().any(|r| r.ends_with("/finish")));
        assert!(cancelled(&log));
    }

    #[tokio::test]
    async fn a_finish_without_result_success_is_unconfirmed() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            omit_finish_result: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a finish without result is not a stored file");
        assert!(super::super::was_applied(&err), "{err:?}");
        assert!(!cancelled(&log), "an accepted finish is not cancelled");
        assert_eq!(finishes(&log), 1);
    }

    #[tokio::test]
    async fn a_cancel_answered_200_with_an_error_is_not_confirmed() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            finish_status: Some(400),
            cancel_http_ok_but_error: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a refused finish");
        let text = format!("{err}");
        assert!(text.contains("could not be confirmed"), "{text}");
        assert!(!text.contains("was cancelled"), "{text}");
        assert!(
            !text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
        assert!(!super::super::was_applied(&err), "{err:?}");
        assert!(cancelled(&log));
    }

    #[tokio::test]
    async fn a_cancel_answered_200_with_a_page_is_not_confirmed() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            finish_status: Some(400),
            cancel_http_ok_but_garbage: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a refused finish");
        let text = format!("{err}");
        assert!(text.contains("could not be confirmed"), "{text}");
        assert!(!text.contains("was cancelled"), "{text}");
        assert!(
            !text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
        assert!(!text.contains("gateway"), "{text}");
        assert!(!super::super::was_applied(&err), "{err:?}");
        assert!(cancelled(&log));
    }

    /// Stop while the cancel request is unanswered must still close the
    /// session: the guard stays armed until that request returns, so dropping
    /// the upload spawns another cancel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_upload_during_cancel_cancels_again() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            omit_chunk_hash: true,
            stall_first_cancel: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let path = file.path().to_str().unwrap().to_string();
        let upload = tokio::spawn(async move { provider.upload(&path, "/big.bin", None).await });
        let started = std::time::Instant::now();
        loop {
            let deletes = requests(&log)
                .iter()
                .filter(|request| request.contains("DELETE"))
                .count();
            if deletes >= 1 {
                break;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the cancel request never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        upload.abort();
        let started = std::time::Instant::now();
        loop {
            let deletes = requests(&log)
                .iter()
                .filter(|request| request.contains("DELETE"))
                .count();
            if deletes >= 2 {
                break;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "dropping the upload during cancel left deletes={deletes}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let release = std::sync::Arc::clone(&log.lock().unwrap().release_first_cancel);
        tokio::time::timeout(std::time::Duration::from_secs(5), release.wait())
            .await
            .expect("first cancel reply release handshake completed");
    }

    #[tokio::test]
    async fn a_redirected_chunk_is_not_followed() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            redirect_chunk: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("a redirect is a failed chunk");
        assert!(!super::super::was_applied(&err), "{err:?}");
        assert_eq!(log.lock().unwrap().evil_hits, 0);
        assert!(
            requests(&log)
                .iter()
                .any(|r| r == "POST /3/drive/987654/upload/session/tok/chunk"),
            "{:?}",
            requests(&log)
        );
        assert!(!requests(&log).iter().any(|r| r.ends_with("/finish")));
        assert!(cancelled(&log));
    }

    #[tokio::test]
    async fn an_empty_finish_hash_that_does_not_match_is_left_in_place() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            empty_finish_hash: true,
            lookup_mismatch: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("the looked-up hash does not match");
        let text = format!("{err}");
        assert!(text.contains("left in place"), "{text}");
        assert!(
            text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
        assert!(!requests(&log)
            .iter()
            .any(|r| r == "DELETE /2/drive/987654/files/77"));
    }

    #[tokio::test]
    async fn a_trash_kdrive_refuses_does_not_say_the_file_was_moved() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble {
            alter_file: true,
            refuse_trash: true,
            ..Default::default()
        })
        .await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let err = provider
            .upload(file.path().to_str().unwrap(), "/big.bin", None)
            .await
            .expect_err("the hash does not match");
        let text = format!("{err}");
        assert!(!text.contains("was moved"), "{text}");
        assert!(text.contains("left in place"), "{text}");
        assert!(requests(&log)
            .iter()
            .any(|r| r == "DELETE /2/drive/987654/files/77"));
    }

    #[tokio::test]
    async fn a_refused_finish_whose_cancel_fails_does_not_claim_it_or_echo_the_token() {
        let (result, _log) = graph_session_of_two(
            SessionDouble {
                finish_status: Some(400),
                refuse_cancel: true,
                echo_token: true,
                ..Default::default()
            },
            |first, last| vec![first, last],
        )
        .await;
        let err = result.expect_err("finish and cancel both refused");
        let text = format!("{err} {err:?}");
        assert!(!text.contains("SYNTHETICTOKEN9"), "{text}");
        assert!(!text.contains("was cancelled"), "{text}");
        assert!(text.contains("could not be confirmed"), "{text}");
        assert!(
            !text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_replaced_path_between_chunks_is_refused_before_finish() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let total = KDRIVE_CHUNK_SIZE + 5;
        let file = sparse_file(total);
        let dest = file.path().to_path_buf();
        let mut other = sparse_file(total);
        {
            use std::io::{Seek, SeekFrom, Write};
            let out = other.as_file_mut();
            out.seek(SeekFrom::Start(KDRIVE_CHUNK_SIZE)).unwrap();
            out.write_all(&[0xFF; 5]).unwrap();
        }
        let replaced = dest.clone();
        let repl = other.path().to_path_buf();
        let err = provider
            .upload(
                dest.to_str().unwrap(),
                "/big.bin",
                Some(Box::new(move |sent, _| {
                    if sent == KDRIVE_CHUNK_SIZE {
                        std::fs::remove_file(&replaced).unwrap();
                        std::fs::rename(&repl, &replaced).unwrap();
                    }
                })),
            )
            .await
            .expect_err("replacing the source path must refuse commit");
        assert!(
            err.to_string()
                .contains(super::super::upload_source::UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
        let zeros = kdrive_hex(xxhash_rust::xxh3::xxh3_64(&[0u8; 5]));
        let filled = kdrive_hex(xxhash_rust::xxh3::xxh3_64(&[0xFF; 5]));
        let second = log.lock().unwrap().chunks[1].2.clone();
        assert_eq!(second, zeros);
        assert_ne!(second, filled);
        let reqs = requests(&log);
        assert!(
            !reqs.iter().any(|r| r.contains("/finish")),
            "path replacement must not reach finish: {reqs:?}"
        );
        assert!(cancelled(&log), "path replacement must cancel: {reqs:?}");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fifo_replacing_the_source_between_chunks_is_refused_before_finish() {
        use std::os::unix::ffi::OsStrExt;

        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let dest = file.path().to_path_buf();
        let replaced = dest.clone();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            provider.upload(
                dest.to_str().unwrap(),
                "/big.bin",
                Some(Box::new(move |sent, _| {
                    if sent == KDRIVE_CHUNK_SIZE {
                        std::fs::remove_file(&replaced).unwrap();
                        let path = std::ffi::CString::new(replaced.as_os_str().as_bytes()).unwrap();
                        // SAFETY: the path is NUL-terminated and lives for the call.
                        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                    }
                })),
            ),
        )
        .await;
        let err = match outcome {
            Ok(Ok(())) => panic!("a FIFO replacement must not finish the upload"),
            Ok(Err(error)) => error,
            Err(_) => {
                use std::os::unix::fs::OpenOptionsExt;
                let _writer = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&dest);
                panic!("the final source check waited for a writer on the FIFO");
            }
        };
        assert!(
            err.to_string()
                .contains(super::super::upload_source::UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
        let reqs = requests(&log);
        assert!(
            !reqs.iter().any(|r| r.contains("/finish")),
            "FIFO replacement must not reach finish: {reqs:?}"
        );
        assert!(cancelled(&log), "FIFO replacement must cancel: {reqs:?}");
    }

    /// The default test runtime is one thread. A blocking wait there never
    /// reaches the spawned upload, so this test keeps a second worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_upload_after_the_first_chunk_cancels_once() {
        let (mut provider, log) = provider_on_kdrive_sessions(SessionDouble::default()).await;
        let file = sparse_file(KDRIVE_CHUNK_SIZE + 5);
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let task = tokio::spawn(async move {
            provider
                .upload(
                    file.path().to_str().unwrap(),
                    "/big.bin",
                    Some(Box::new(move |sent, _| {
                        if sent == KDRIVE_CHUNK_SIZE {
                            let _ = arrived_tx.send(());
                            let _ = release_rx.lock().unwrap().recv();
                        }
                    })),
                )
                .await
        });
        arrived_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the first chunk reports progress");
        task.abort();
        let _ = release_tx.send(());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let cancels = requests(&log)
                .iter()
                .filter(|r| r.as_str() == "DELETE /2/drive/987654/upload/session/tok")
                .count();
            if cancels == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "cancels {cancels}: {:?}",
                requests(&log)
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let cancels = requests(&log)
            .iter()
            .filter(|r| r.as_str() == "DELETE /2/drive/987654/upload/session/tok")
            .count();
        assert_eq!(cancels, 1, "{:?}", requests(&log));
    }

    /// Finish whose body stops early. `success` is a 200; otherwise a 400.
    /// The count is how many DELETE the server saw, including one that
    /// arrives after the error is returned.
    async fn truncated_finish(success: bool) -> (ProviderError, u32) {
        use std::sync::atomic::{AtomicU32, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let deletes = std::sync::Arc::new(AtomicU32::new(0));
        let seen_deletes = std::sync::Arc::clone(&deletes);
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let mut seen = 0usize;
                loop {
                    let n = sock.read(&mut buf[seen..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen += n;
                    if buf[..seen].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if seen + 1 >= buf.len() {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..seen]);
                let bytes: &[u8] = if head.contains("DELETE") {
                    seen_deletes.fetch_add(1, Ordering::SeqCst);
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{\"result\":\"error\",\"error\":{\"code\":\"upload_error\"}}"
                } else if success {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{\"result\":"
                } else {
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{\"error\":"
                };
                let _ = sock.write_all(bytes).await;
            }
        });
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        let total = KDRIVE_CHUNK_SIZE + 5;
        let session = KDriveChunkSession {
            token: "SYNTHETICTOKEN9".to_string(),
            upload_url: format!("http://{addr}"),
            part: KDRIVE_CHUNK_SIZE,
            total,
        };
        let parts = [1u32, 2].map(|part_number| UploadedPart {
            part_number,
            etag: "00".to_string(),
        });
        let err = provider
            .finish_chunk_session(&session, &parts)
            .await
            .expect_err("truncated finish");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        (err, deletes.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_truncated_successful_finish_is_unconfirmed_and_hides_the_token() {
        let (err, deletes) = truncated_finish(true).await;
        let text = format!("{err} {err:?}");
        assert!(super::super::was_applied(&err), "{text}");
        assert!(!text.contains("SYNTHETICTOKEN9"), "{text}");
        assert!(text.contains("list its versions again"), "{text}");
        assert_eq!(deletes, 0, "an unconfirmed finish is not cancelled");
    }

    #[tokio::test]
    async fn a_truncated_refusal_still_cleans_up_and_hides_the_token() {
        let (err, deletes) = truncated_finish(false).await;
        assert!(deletes >= 1, "a refused finish still attempts cleanup");
        let text = format!("{err} {err:?}");
        assert!(!super::super::was_applied(&err), "{text}");
        assert!(!text.contains("SYNTHETICTOKEN9"), "{text}");
        assert!(!text.contains("was cancelled"), "{text}");
        assert!(text.contains("could not be confirmed"), "{text}");
        assert!(
            !text.contains(super::super::MULTIPART_RESTART_UPLOAD_HINT),
            "{text}"
        );
    }

    /// A file of `len` bytes that differ from block to block (`seed` picks
    /// the sequence), so a chunk out of place changes the file's hash.
    fn live_file(dir: &std::path::Path, name: &str, len: u64, seed: u64) -> String {
        use std::io::Write;
        let path = dir.join(name);
        let mut out = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let (mut written, mut block) = (0u64, 0u64);
        while written < len {
            let mut buf = Vec::with_capacity(1 << 20);
            while buf.len() < 1 << 20 {
                let word = xxhash_rust::xxh3::xxh3_64_with_seed(&block.to_le_bytes(), seed);
                buf.extend_from_slice(&word.to_le_bytes());
                block += 1;
            }
            let n = ((len - written) as usize).min(buf.len());
            out.write_all(&buf[..n]).unwrap();
            written += n as u64;
        }
        out.flush().unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Length and XXH3 of a local file, `None` when it cannot be read (a
    /// read back that failed), so the run still reaches its cleanup.
    fn live_digest(path: &str) -> Option<(u64, u64)> {
        let bytes = std::fs::read(path).ok()?;
        Some((bytes.len() as u64, xxhash_rust::xxh3::xxh3_64(&bytes)))
    }

    /// The upload session against the real kDrive of the saved profile
    /// `AEROFTP_LIVE_KDRIVE_PROFILE`, in a new folder inside
    /// `AEROFTP_LIVE_KDRIVE_FOLDER` (an existing folder kept for tests),
    /// removed at the end, whatever the scenarios gave:
    /// 1. `upload()` of a file of three chunks, read back byte for byte;
    /// 2. a chunk sent again with the same bytes, the receipts handed over
    ///    last chunk first, read back byte for byte; then a chunk sent again
    ///    with other bytes, which kDrive refuses at the finish, leaving no
    ///    file;
    /// 3. a cancel, then a second cancel of the same session.
    ///
    /// For the production vault build without debug assertions:
    /// `cargo test --lib --config 'profile.test.package.aeroftp.debug-assertions=false'
    /// live_kdrive_chunk_session -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "live: writes to the kDrive of a saved profile"]
    async fn live_kdrive_chunk_session() {
        use crate::credential_store::CredentialStore;
        let name = std::env::var("AEROFTP_LIVE_KDRIVE_PROFILE")
            .expect("AEROFTP_LIVE_KDRIVE_PROFILE: the saved kDrive profile to use");
        // The folder kept for tests: the run writes only in a new folder
        // inside it and removes that folder at the end.
        let parent = std::env::var("AEROFTP_LIVE_KDRIVE_FOLDER")
            .expect("AEROFTP_LIVE_KDRIVE_FOLDER: an existing folder kept for tests");
        assert_eq!(CredentialStore::init().expect("open the vault"), "OK");
        let store = CredentialStore::from_cache().expect("the vault is open");
        let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)
            .expect("list the saved profiles");
        let profile = profiles
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name.as_str()))
            .unwrap_or_else(|| panic!("no saved profile named {name}"));
        let config = crate::cloud_config::CloudConfig {
            enabled: true,
            cloud_name: "live kDrive chunks".to_string(),
            server_profile: name.clone(),
            server_profile_id: profile
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            protocol_type: "kdrive".to_string(),
            connection_params: serde_json::json!({}),
            remote_folder: "/".to_string(),
            ..crate::cloud_config::CloudConfig::default()
        };
        let mut provider = crate::cloud_provider_factory::create_cloud_provider(&config)
            .await
            .expect("open the kDrive profile");
        let provider = &mut *provider;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            provider
                .exists(&parent)
                .await
                .expect("look up the test folder"),
            "{parent} does not exist: create the folder kept for tests first"
        );
        // Every local file is made before the run folder: from the mkdir to
        // the cleanup nothing may panic.
        let dir = tempfile::tempdir().unwrap();
        let local = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let big = live_file(
            dir.path(),
            "big.bin",
            2 * KDRIVE_CHUNK_SIZE + 7 * 1024 * 1024 + 3,
            1,
        );
        let total = KDRIVE_CHUNK_SIZE + 3 * 1024 * 1024;
        let twice = live_file(dir.path(), "twice.bin", total, 2);
        let (big_back, twice_back) = (local("big.back"), local("twice.back"));
        let run = format!("{parent}/chunk-{stamp}");
        provider.mkdir(&run).await.expect("make the run folder");
        eprintln!("live folder: {run}");
        let mut failures = Vec::new();

        // 1. upload() of three chunks.
        let remote = format!("{run}/big.bin");
        match provider.upload(&big, &remote, None).await {
            Ok(()) => {
                let back = &big_back;
                if let Err(e) = provider.download(&remote, back, None).await {
                    failures.push(format!("big read back failed: {e}"));
                }
                let (sent, read) = (live_digest(&big), live_digest(back));
                eprintln!("1 upload(): sent {sent:?}, read back {read:?}");
                if sent != read {
                    failures.push(format!("1: read back {read:?}, sent {sent:?}"));
                }
            }
            Err(e) => failures.push(format!("1: upload failed: {e}")),
        }

        // 2a. chunk 1 sent twice with the same bytes, receipts last chunk
        // first: kDrive takes it, and the file read back is the one sent.
        let tail = || PartBody::disk_slice(&twice, KDRIVE_CHUNK_SIZE, total - KDRIVE_CHUNK_SIZE);
        let head = || PartBody::disk_slice(&twice, 0, KDRIVE_CHUNK_SIZE);
        let remote = format!("{run}/twice.bin");
        let outcome = async {
            let handle = provider
                .begin_multipart_upload(&remote, total, None, Some(&twice))
                .await?;
            let last = provider.upload_part_body(&handle, 2, tail()).await?;
            provider.upload_part_body(&handle, 1, head()).await?;
            let first = provider.upload_part_body(&handle, 1, head()).await?;
            provider
                .complete_multipart_upload(handle, vec![last, first])
                .await
        }
        .await;
        match outcome {
            Ok(()) => {
                let back = &twice_back;
                if let Err(e) = provider.download(&remote, back, None).await {
                    failures.push(format!("twice read back failed: {e}"));
                }
                let (sent, read) = (live_digest(&twice), live_digest(back));
                eprintln!("2a same bytes twice: sent {sent:?}, read back {read:?}");
                if sent != read {
                    failures.push(format!("2a: read back {read:?}, sent {sent:?}"));
                }
            }
            Err(e) => failures.push(format!("2a: same bytes sent twice failed: {e}")),
        }

        // 2b. chunk 1 sent again with other bytes: kDrive refuses the finish,
        // the session is cancelled and no file is left.
        let remote = format!("{run}/other.bin");
        let outcome = async {
            let handle = provider
                .begin_multipart_upload(&remote, total, None, Some(&twice))
                .await?;
            provider
                .upload_part_body(
                    &handle,
                    1,
                    PartBody::owned(vec![0xAB; KDRIVE_CHUNK_SIZE as usize]),
                )
                .await?;
            let first = provider.upload_part_body(&handle, 1, head()).await?;
            let last = provider.upload_part_body(&handle, 2, tail()).await?;
            provider
                .complete_multipart_upload(handle, vec![first, last])
                .await
        }
        .await;
        match outcome {
            Err(e)
                if e.to_string()
                    .contains("file changed while it was being sent") =>
            {
                eprintln!("2b other bytes: refused: {e}")
            }
            other => failures.push(format!("2b: other bytes sent twice gave {other:?}")),
        }
        match provider.exists(&remote).await {
            Ok(false) => {}
            other => failures.push(format!("2b: a refused session left a file: {other:?}")),
        }

        // 3. a cancel, then a second one.
        let remote = format!("{run}/cancelled.bin");
        let outcome = async {
            let handle = provider
                .begin_multipart_upload(&remote, KDRIVE_CHUNK_SIZE + 5, None, None)
                .await?;
            provider
                .upload_part_body(&handle, 2, PartBody::owned(vec![7; 5]))
                .await?;
            provider.abort_multipart_upload(handle.clone()).await?;
            eprintln!("3 first cancel: ok");
            provider.abort_multipart_upload(handle).await
        }
        .await;
        match outcome {
            Ok(()) => eprintln!("3 second cancel: ok"),
            Err(e) => failures.push(format!("3: cancel failed: {e}")),
        }
        match provider.exists(&remote).await {
            Ok(false) => {}
            other => failures.push(format!("3: cancelled upload left a file: {other:?}")),
        }

        // The folder was created by path. Deleting that path again can trash
        // a different folder that took the name. There is no id to delete,
        // so the folder stays and the operator removes it by hand.
        eprintln!(
            "cleanup left {run} in place: remove that folder by hand if it is still the test folder"
        );
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// A Stop pressed while the copy still looks things up sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.starts_with("POST") {
                fixture::reply(200, r#"{"result":"success","data":{"id":12,"name":"b.txt","type":"file"}}"#)
            } else {
                fixture::reply(200, r#"{"result":"success","data":[{"id":11,"name":"a.txt","type":"file","size":1}]}"#)
            }
        })
        .await;
        let mut provider = test_provider();
        provider.connected = true;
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

    /// An upload session is still closed after a Stop, also when that is
    /// refused at first.
    #[tokio::test]
    async fn a_stop_still_closes_the_upload_session() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|_, nth| {
            fixture::reply(
                if nth == 1 { 429 } else { 200 },
                r#"{"result":"success","data":true}"#,
            )
        })
        .await;
        let mut provider = test_provider();
        provider.connected = true;
        provider.api_base_override = Some(base.clone());
        let session = KDriveChunkSession {
            token: "T".into(),
            upload_url: base,
            part: 1,
            total: 1,
        };
        seen.stop_on(Some("DELETE"));
        let closed = async { Ok(provider.drop_chunk_session(&session).await) };
        let outcome = stoppable(seen.as_ref(), closed).await.expect("closed");
        assert!(matches!(outcome, SessionCleanup::Confirmed));
        assert_eq!(seen.count("DELETE"), 2);
    }
}
